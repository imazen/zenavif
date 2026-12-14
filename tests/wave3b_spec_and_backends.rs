//! Wave 3B spec compliance & cross-backend integration tests:
//! - `iloc` methods 1 (`idat`) and 2 (`item_offset`) + cycles/bounds
//! - `iden` derived item chains & multi-step transforms + cycles
//! - `iovl` multi-layer overlays (16-bit RGBA fill, signed negative offsets, clipping, alpha, transforms)
//! - Progressive `a1lx` / `lsel` / `a1op` operating point & byte-prefix culling
//! - Streaming seekable `moov` / `mdat` animation (`AnimationDecoder::from_reader` +
//!   `AvifDecodeJob::animation_frame_decoder_from_reader`) on both `Rav1dSafe` and `Zenav1Aom`

use std::borrow::Cow;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use enough::Unstoppable;
use zenavif::{
    AnimationDecoder, AvifDecoderConfig, DecodeBackend, DecoderConfig, ManagedAvifDecoder,
};
use zenavif_parse::AvifParser;
use zencodec::OrientationHint;
use zencodec::decode::{Decode, DecodeJob, DecoderConfig as _};
use zencodec::operation::PolicySet;
use zencodec::source::{ReadAt, ReadAtShim, SliceReadAt, SourceError};
use zencodec::storage::StorageBudget;
use zencodec_io::{CollectSink, DriveOptions, PolicyDecoder, drive_from_read_at, drive_from_slice};
use zenpixels::PixelFormat;

// ============================================================================
// Minimal ISOBMFF box builder + Spy readers for synthetic & incremental tests
// ============================================================================

fn full_box(fourcc: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let total = 12 + body.len() as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.push(version);
    out.push(((flags >> 16) & 0xFF) as u8);
    out.push(((flags >> 8) & 0xFF) as u8);
    out.push((flags & 0xFF) as u8);
    out.extend_from_slice(body);
    out
}

fn plain_box(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let total = 8 + body.len() as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(body);
    out
}

fn ftyp_avif() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"avif");
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(b"avif");
    body.extend_from_slice(b"miaf");
    plain_box(b"ftyp", &body)
}

fn hdlr_pict() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(b"pict");
    body.extend_from_slice(&[0u8; 12]);
    body.push(0);
    full_box(b"hdlr", 0, 0, &body)
}

fn pitm_v0(id: u16) -> Vec<u8> {
    full_box(b"pitm", 0, 0, &id.to_be_bytes())
}

fn infe_v2(item_id: u16, item_type: &[u8; 4]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&item_id.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes()); // protection_index
    body.extend_from_slice(item_type);
    body.push(0); // item_name ""
    full_box(b"infe", 2, 0, &body)
}

fn iinf_v0(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&(entries.len() as u16).to_be_bytes());
    for e in entries {
        body.extend_from_slice(e);
    }
    full_box(b"iinf", 0, 0, &body)
}

fn iref_single(ref_type: &[u8; 4], from_id: u16, to_ids: &[u16]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&from_id.to_be_bytes());
    body.extend_from_slice(&(to_ids.len() as u16).to_be_bytes());
    for &to in to_ids {
        body.extend_from_slice(&to.to_be_bytes());
    }
    plain_box(ref_type, &body)
}

fn iref_box(refs: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for r in refs {
        body.extend_from_slice(r);
    }
    full_box(b"iref", 0, 0, &body)
}

struct IlocItemSpec {
    item_id: u16,
    method: u8,
    extents: Vec<(u64, u64, u64)>, // (extent_index, offset, length)
}

fn iloc_v1_u32(items: &[IlocItemSpec]) -> Vec<u8> {
    let mut body = Vec::new();
    body.push((4u8 << 4) | 4u8); // offset_size=4, length_size=4
    body.push((4u8 << 4) | 4u8); // base_offset_size=4, index_size=4
    body.extend_from_slice(&(items.len() as u16).to_be_bytes());
    for item in items {
        body.extend_from_slice(&item.item_id.to_be_bytes());
        body.extend_from_slice(&u16::from(item.method & 0x0F).to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes()); // data_reference_index
        body.extend_from_slice(&0u32.to_be_bytes()); // base_offset = 0
        body.extend_from_slice(&(item.extents.len() as u16).to_be_bytes());
        for &(idx, off, len) in &item.extents {
            body.extend_from_slice(&(idx as u32).to_be_bytes());
            body.extend_from_slice(&(off as u32).to_be_bytes());
            body.extend_from_slice(&(len as u32).to_be_bytes());
        }
    }
    full_box(b"iloc", 1, 0, &body)
}

fn prop_ispe(w: u32, h: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&w.to_be_bytes());
    body.extend_from_slice(&h.to_be_bytes());
    full_box(b"ispe", 0, 0, &body)
}

fn prop_av1c(av1c: &zenavif_parse::AV1Config) -> Vec<u8> {
    let mut b = [0u8; 4];
    b[0] = 0x81; // marker=1, version=1
    b[1] = (av1c.profile << 5) | (av1c.level & 0x1F);
    let high_bitdepth = u8::from(av1c.bit_depth > 8);
    let twelve_bit = u8::from(av1c.bit_depth == 12);
    b[2] = ((av1c.tier & 1) << 7)
        | (high_bitdepth << 6)
        | (twelve_bit << 5)
        | (u8::from(av1c.monochrome) << 4)
        | ((av1c.chroma_subsampling_x & 1) << 3)
        | ((av1c.chroma_subsampling_y & 1) << 2)
        | (av1c.chroma_sample_position & 3);
    b[3] = 0;
    plain_box(b"av1C", &b)
}

fn prop_colr_nclx(cp: u16, tc: u16, mc: u16, full: bool) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"nclx");
    body.extend_from_slice(&cp.to_be_bytes());
    body.extend_from_slice(&tc.to_be_bytes());
    body.extend_from_slice(&mc.to_be_bytes());
    body.push(if full { 0x80 } else { 0x00 });
    plain_box(b"colr", &body)
}

fn prop_irot(angle: u16) -> Vec<u8> {
    let code = match angle {
        0 => 0,
        90 => 1,
        180 => 2,
        270 => 3,
        _ => panic!("bad irot angle"),
    };
    plain_box(b"irot", &[code])
}

fn prop_imir(axis: u8) -> Vec<u8> {
    plain_box(b"imir", &[axis & 1])
}

#[allow(clippy::too_many_arguments)]
fn prop_clap(
    wn: u32,
    wd: u32,
    hn: u32,
    hd: u32,
    hon: i32,
    hod: u32,
    von: i32,
    vod: u32,
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&wn.to_be_bytes());
    body.extend_from_slice(&wd.to_be_bytes());
    body.extend_from_slice(&hn.to_be_bytes());
    body.extend_from_slice(&hd.to_be_bytes());
    body.extend_from_slice(&hon.to_be_bytes());
    body.extend_from_slice(&hod.to_be_bytes());
    body.extend_from_slice(&von.to_be_bytes());
    body.extend_from_slice(&vod.to_be_bytes());
    plain_box(b"clap", &body)
}

fn prop_auxc_alpha() -> Vec<u8> {
    full_box(
        b"auxC",
        0,
        0,
        b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha\0",
    )
}

fn prop_a1lx(sizes: [u32; 3], large: bool) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(u8::from(large));
    for s in sizes {
        if large {
            body.extend_from_slice(&s.to_be_bytes());
        } else {
            body.extend_from_slice(&(s as u16).to_be_bytes());
        }
    }
    plain_box(b"a1lx", &body)
}

fn prop_lsel(layer_id: u16) -> Vec<u8> {
    plain_box(b"lsel", &layer_id.to_be_bytes())
}

fn prop_a1op(op_index: u8) -> Vec<u8> {
    plain_box(b"a1op", &[op_index])
}

fn grid_descriptor(rows: u8, cols: u8, out_w: u16, out_h: u16) -> Vec<u8> {
    let mut out = vec![0u8, 0, rows - 1, cols - 1];
    out.extend_from_slice(&out_w.to_be_bytes());
    out.extend_from_slice(&out_h.to_be_bytes());
    out
}

fn iprp_box(props: &[Vec<u8>], assocs: &[(u16, &[(u8, bool)])]) -> Vec<u8> {
    let mut ipco_body = Vec::new();
    for p in props {
        ipco_body.extend_from_slice(p);
    }
    let ipco = plain_box(b"ipco", &ipco_body);

    let mut ipma_body = Vec::new();
    ipma_body.extend_from_slice(&(assocs.len() as u32).to_be_bytes());
    for &(item_id, list) in assocs {
        ipma_body.extend_from_slice(&item_id.to_be_bytes());
        ipma_body.push(list.len() as u8);
        for &(prop_idx, essential) in list {
            ipma_body.push((u8::from(essential) << 7) | (prop_idx & 0x7F));
        }
    }
    let ipma = full_box(b"ipma", 0, 0, &ipma_body);

    let mut body = Vec::new();
    body.extend_from_slice(&ipco);
    body.extend_from_slice(&ipma);
    plain_box(b"iprp", &body)
}

fn iovl_descriptor(
    flags: u8,
    fill: [u16; 4],
    out_w: u32,
    out_h: u32,
    offsets: &[(i32, i32)],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0); // version
    out.push(flags);
    for c in fill {
        out.extend_from_slice(&c.to_be_bytes());
    }
    let large = (flags & 1) != 0;
    if large {
        out.extend_from_slice(&out_w.to_be_bytes());
        out.extend_from_slice(&out_h.to_be_bytes());
        for &(hx, vy) in offsets {
            out.extend_from_slice(&hx.to_be_bytes());
            out.extend_from_slice(&vy.to_be_bytes());
        }
    } else {
        out.extend_from_slice(&(out_w as u16).to_be_bytes());
        out.extend_from_slice(&(out_h as u16).to_be_bytes());
        for &(hx, vy) in offsets {
            out.extend_from_slice(&(hx as i16).to_be_bytes());
            out.extend_from_slice(&(vy as i16).to_be_bytes());
        }
    }
    out
}

/// Assemble a complete AVIF container placing `mdat` payloads at exact patched
/// file offsets. `mdat_chunks` gives `(item_id_for_placeholder_replacement, bytes)`
/// with a closure rewriting `iloc` offsets once final `mdat` start offset is known.
fn assemble_avif_with_mdat(
    meta_children_fn: impl Fn(u64) -> Vec<u8>,
    mdat_payload: &[u8],
) -> Vec<u8> {
    let ftyp = ftyp_avif();
    // Probe meta size at dummy offset 0 first (iloc v1 u32 uses fixed 4-byte offsets!).
    let meta_dummy = full_box(b"meta", 0, 0, &meta_children_fn(0));
    let mdat_payload_offset = (ftyp.len() + meta_dummy.len() + 8) as u64;
    let meta_real = full_box(b"meta", 0, 0, &meta_children_fn(mdat_payload_offset));
    assert_eq!(meta_dummy.len(), meta_real.len());

    let mut file = Vec::new();
    file.extend_from_slice(&ftyp);
    file.extend_from_slice(&meta_real);
    file.extend_from_slice(&plain_box(b"mdat", mdat_payload));
    file
}

#[derive(Clone)]
struct SpyReadAt {
    data: Arc<Vec<u8>>,
    reads: Arc<Mutex<Vec<Range<u64>>>>,
}

impl SpyReadAt {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data: Arc::new(data),
            reads: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn ranges(&self) -> Vec<Range<u64>> {
        self.reads.lock().unwrap().clone()
    }
}

impl ReadAt for SpyReadAt {
    type Error = SourceError;

    fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> Result<(), Self::Error> {
        let end = offset
            .checked_add(dst.len() as u64)
            .ok_or(SourceError::UnexpectedEof {
                offset,
                len: dst.len() as u64,
                total: Some(self.data.len() as u64),
            })?;
        if end > self.data.len() as u64 {
            return Err(SourceError::UnexpectedEof {
                offset,
                len: dst.len() as u64,
                total: Some(self.data.len() as u64),
            });
        }
        self.reads.lock().unwrap().push(offset..end);
        dst.copy_from_slice(&self.data[offset as usize..end as usize]);
        Ok(())
    }

    fn len(&mut self) -> Result<u64, Self::Error> {
        Ok(self.data.len() as u64)
    }

    fn len_hint(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }
}

#[derive(Clone)]
struct SpyReadSeek {
    inner: Cursor<Vec<u8>>,
    reads: Arc<Mutex<Vec<Range<u64>>>>,
}

impl SpyReadSeek {
    fn new(data: Vec<u8>) -> Self {
        Self {
            inner: Cursor::new(data),
            reads: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn ranges(&self) -> Vec<Range<u64>> {
        self.reads.lock().unwrap().clone()
    }

    fn clear_log(&self) {
        self.reads.lock().unwrap().clear();
    }
}

impl Read for SpyReadSeek {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let pos = self.inner.position();
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.reads.lock().unwrap().push(pos..pos + n as u64);
        }
        Ok(n)
    }
}

impl Seek for SpyReadSeek {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn config_with_backend(backend: DecodeBackend) -> AvifDecoderConfig {
    let mut cfg = AvifDecoderConfig::new();
    *cfg.inner_mut() = cfg.inner().clone().decode_backend(backend);
    cfg
}

fn decode_zencodec_all_paths(
    data: &[u8],
    backend: DecodeBackend,
    hint: OrientationHint,
) -> Vec<(String, u32, u32, PixelFormat, Vec<u8>)> {
    let mut out = Vec::new();
    let cfg = config_with_backend(backend);

    // 1. Buffered
    let dec_out = cfg
        .clone()
        .job()
        .with_orientation(hint)
        .decoder(Cow::Borrowed(data), &[])
        .expect("buffered open")
        .decode()
        .expect("buffered decode");
    let info = dec_out.info();
    let pix = dec_out.pixels();
    out.push((
        "buffered".into(),
        info.width,
        info.height,
        pix.format().clone(),
        pix.to_contiguous_bytes().unwrap().into_owned(),
    ));

    // 2. Push streaming
    let mut sink = CollectSink::new();
    let push_info = cfg
        .clone()
        .job()
        .with_orientation(hint)
        .push_decoder(Cow::Borrowed(data), &mut sink, &[])
        .expect("push decode");
    out.push((
        "push".into(),
        push_info.width,
        push_info.height,
        sink.pixel_format().unwrap(),
        sink.bytes().to_vec(),
    ));

    // 3. Seekable ReadAt
    let mut sink = CollectSink::new();
    let mut shim = ReadAtShim(SpyReadAt::new(data.to_vec()));
    let seek_info = cfg
        .clone()
        .job()
        .with_orientation(hint)
        .push_decoder_from_source(&mut shim, &mut sink, &[])
        .expect("seekable decode");
    out.push((
        "seekable".into(),
        seek_info.width,
        seek_info.height,
        sink.pixel_format().unwrap(),
        sink.bytes().to_vec(),
    ));

    // 4. Incremental sans-I/O coroutine
    let mut sink = CollectSink::new();
    let mut inc = cfg
        .clone()
        .job()
        .with_orientation(hint)
        .dyn_incremental_decoder(&[])
        .expect("inc open");
    let (inc_info, _) =
        drive_from_slice(&mut *inc, data, &mut sink, None, 1024).expect("inc decode");
    out.push((
        "incremental".into(),
        inc_info.width,
        inc_info.height,
        sink.pixel_format().unwrap(),
        sink.bytes().to_vec(),
    ));

    // 5. Controlled sans-I/O coroutine
    let mut sink = CollectSink::new();
    let mut src = SliceReadAt::new(data);
    let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
    let ctrl = cfg
        .clone()
        .job()
        .with_orientation(hint)
        .dyn_controlled_decoder(&[], budget)
        .expect("ctrl open");
    let mut policy_dec = PolicyDecoder::new(ctrl, PolicySet::new());
    let (ctrl_info, _) = drive_from_read_at(
        &mut policy_dec,
        &mut src,
        &mut sink,
        None,
        DriveOptions::default(),
    )
    .expect("ctrl decode");
    out.push((
        "controlled".into(),
        ctrl_info.width,
        ctrl_info.height,
        sink.pixel_format().unwrap(),
        sink.bytes().to_vec(),
    ));

    out
}

fn assert_all_paths_identical(
    data: &[u8],
    backend: DecodeBackend,
    hint: OrientationHint,
    label: &str,
) -> (u32, u32, PixelFormat, Vec<u8>) {
    let results = decode_zencodec_all_paths(data, backend, hint);
    let (ref_name, rw, rh, rfmt, rbytes) = &results[0];
    for (name, w, h, fmt, bytes) in &results[1..] {
        assert_eq!((*w, *h), (*rw, *rh), "{label}: {name} vs {ref_name} dims");
        assert_eq!(
            fmt.layout(),
            rfmt.layout(),
            "{label}: {name} vs {ref_name} layout"
        );
        assert_eq!(bytes, rbytes, "{label}: {name} vs {ref_name} pixels differ");
    }
    (*rw, *rh, rfmt.clone(), rbytes.clone())
}

// ============================================================================
// Deliverable 5 Tests: iloc method 1 & 2, iden chains, iovl overlays
// ============================================================================

#[test]
fn iloc_method1_idat_and_method2_item_offset_parity_and_cycles() {
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let base_parser = AvifParser::from_bytes(&base).unwrap();
    let (_, _, _, exp_bytes) = assert_all_paths_identical(
        &base,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "iloc_base",
    );
    let av1_bytes = base_parser.primary_data().unwrap().into_owned();
    let av1c = base_parser.av1_config().cloned().unwrap();

    // Split AV1 payload into two pieces: head in `idat`, tail in `mdat`.
    let split = av1_bytes.len() / 2;
    let head_idat = &av1_bytes[..split];
    let tail_mdat = &av1_bytes[split..];

    // Variant A: primary uses construction_method=1 (`idat`) directly.
    let avif_idat = assemble_avif_with_mdat(
        |_| {
            let idat_box = plain_box(b"idat", &av1_bytes);
            let props = iprp_box(
                &[
                    prop_ispe(5, 3),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[(1, &[(1, false), (2, true), (3, false)])],
            );
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 1,
                method: 1,
                extents: vec![(0, 0, av1_bytes.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01")]),
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &[],
    );

    // Variant B: item 1 uses construction_method=2 (`item_offset`), assembling
    // slices from item 10 (idat with leading padding) and item 11 (mdat with
    // leading padding).
    let mut mdat_buf = b"JUNK_PAD".to_vec();
    mdat_buf.extend_from_slice(tail_mdat);
    let mut idat_buf = b"HDR".to_vec();
    idat_buf.extend_from_slice(head_idat);

    let avif_method2 = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &idat_buf);
            let props = iprp_box(
                &[
                    prop_ispe(5, 3),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[(1, &[(1, false), (2, true), (3, false)])],
            );
            let iref = iref_box(&[iref_single(b"iloc", 1, &[10, 11])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 2,
                    extents: vec![
                        (1, 3, head_idat.len() as u64),
                        (2, 8, tail_mdat.len() as u64),
                    ],
                },
                IlocItemSpec {
                    item_id: 10,
                    method: 1,
                    extents: vec![(0, 0, idat_buf.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 11,
                    method: 0,
                    extents: vec![(0, mdat_off, mdat_buf.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"av01"),
                    infe_v2(10, b"mdat"),
                    infe_v2(11, b"mdat"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &mdat_buf,
    );

    for (name, data) in [
        ("method1_idat", &avif_idat),
        ("method2_item", &avif_method2),
    ] {
        let (_, _, _, rav_bytes) = assert_all_paths_identical(
            data,
            DecodeBackend::Rav1dSafe,
            OrientationHint::Preserve,
            name,
        );
        assert_eq!(rav_bytes, exp_bytes, "{name} pixel parity vs original");

        #[cfg(feature = "zenav1-aom")]
        {
            let (_, _, _, aom_bytes) = assert_all_paths_identical(
                data,
                DecodeBackend::Zenav1Aom,
                OrientationHint::Preserve,
                name,
            );
            assert_eq!(aom_bytes, exp_bytes, "{name} Zenav1Aom parity");
        }
    }

    // Cycle in `iloc` method 2 must fail cleanly.
    let cycle_avif = assemble_avif_with_mdat(
        |_| {
            let props = iprp_box(
                &[prop_ispe(5, 3), prop_av1c(&av1c)],
                &[(1, &[(1, false), (2, true)])],
            );
            let iref = iref_box(&[iref_single(b"iloc", 1, &[2]), iref_single(b"iloc", 2, &[1])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 2,
                    extents: vec![(1, 0, 10)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 2,
                    extents: vec![(1, 0, 10)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
            ]
            .concat()
        },
        &[],
    );
    assert!(AvifParser::from_bytes(&cycle_avif).is_err());

    // Out-of-bounds `iloc` method 2 offset must fail cleanly.
    let oob_avif = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[prop_ispe(5, 3), prop_av1c(&av1c)],
                &[(1, &[(1, false), (2, true)])],
            );
            let iref = iref_box(&[iref_single(b"iloc", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 2,
                    extents: vec![(1, 0, (av1_bytes.len() + 50) as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, av1_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01"), infe_v2(2, b"mdat")]),
                iref,
                iloc,
                props,
            ]
            .concat()
        },
        &av1_bytes,
    );
    assert!(AvifParser::from_bytes(&oob_avif).is_err());
}

#[test]
fn iden_chain_transforms_parity_and_cycle_rejection() {
    // Source: kodim03_yuv420_8bpc.avif (768x512).
    // Chain: pitm item 1 (iden: outer clap 100x80 at center) ->
    //        item 2 (iden: imir axis=1 horizontal flip) ->
    //        item 3 (av01: irot=90 CCW -> turns 768x512 into 512x768)
    let src = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    let src_parser = AvifParser::from_bytes(&src).unwrap();
    let av1_bytes = src_parser.primary_data().unwrap().into_owned();
    let av1c = src_parser.av1_config().cloned().unwrap();
    let base_pixels = ManagedAvifDecoder::new(&src, &DecoderConfig::new())
        .unwrap()
        .decode(&Unstoppable)
        .unwrap();

    // Expected pixels: irot 90 CCW (= EXIF Rotate270), then flipH, then center crop 100x80.
    let step1 = zenpixels_convert::apply_orientation(
        &base_pixels.as_view(),
        zencodec::Orientation::Rotate270,
    )
    .unwrap();
    let step2 =
        zenpixels_convert::apply_orientation(&step1.as_view(), zencodec::Orientation::FlipH)
            .unwrap();
    assert_eq!((step2.width(), step2.height()), (512, 768));

    let avif_iden = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(768, 512),                  // 1
                    prop_av1c(&av1c),                     // 2
                    prop_colr_nclx(1, 13, 6, false),      // 3
                    prop_irot(90),                        // 4
                    prop_imir(1),                         // 5
                    prop_clap(100, 1, 80, 1, 0, 1, 0, 1), // 6 (even origins on 512x768!)
                    prop_ispe(100, 80),                   // 7
                ],
                &[
                    (3, &[(1, false), (2, true), (3, false), (4, true)]),
                    (2, &[(5, true)]),
                    (1, &[(7, false), (6, true)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2]), iref_single(b"dimg", 2, &[3])]);
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 3,
                method: 0,
                extents: vec![(0, mdat_off, av1_bytes.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iden"),
                    infe_v2(2, b"iden"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
            ]
            .concat()
        },
        &av1_bytes,
    );

    // Check ManagedAvifDecoder directly matches manually oriented + center-cropped buffer.
    let (native_px, native_info) = ManagedAvifDecoder::new(&avif_iden, &DecoderConfig::new())
        .unwrap()
        .decode_full(&Unstoppable)
        .unwrap();
    assert_eq!((native_info.width, native_info.height), (100, 80));
    assert_eq!((native_px.width(), native_px.height()), (100, 80));
    let ox = (512 - 100) / 2;
    let oy = (768 - 80) / 2;
    let step2_view = step2.as_view();
    let nat_view = native_px.as_view();
    for y in 0..80 {
        let exp_row = &step2_view.row(oy + y)[ox as usize * 3..(ox as usize + 100) * 3];
        let got_row = &nat_view.row(y)[..100 * 3];
        assert_eq!(got_row, exp_row, "row {y} mismatch");
    }

    // All 5 zencodec paths (Rav1dSafe & Zenav1Aom) match 0-bit identically.
    let (w, h, _, rav_bytes) = assert_all_paths_identical(
        &avif_iden,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Correct,
        "iden_chain",
    );
    assert_eq!((w, h), (100, 80));
    assert_eq!(
        rav_bytes,
        native_px.as_view().to_contiguous_bytes().unwrap().as_ref()
    );

    #[cfg(feature = "zenav1-aom")]
    {
        let (aw, ah, _, aom_bytes) = assert_all_paths_identical(
            &avif_iden,
            DecodeBackend::Zenav1Aom,
            OrientationHint::Correct,
            "iden_chain_aom",
        );
        assert_eq!((aw, ah), (100, 80));
        assert_eq!(aom_bytes, rav_bytes);
    }

    // iden cycle (1 -> 2 -> 1) must be rejected cleanly.
    let cycle_iden = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[prop_ispe(768, 512), prop_av1c(&av1c)],
                &[(3, &[(1, false), (2, true)])],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2]), iref_single(b"dimg", 2, &[1])]);
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 3,
                method: 0,
                extents: vec![(0, mdat_off, av1_bytes.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iden"),
                    infe_v2(2, b"iden"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
            ]
            .concat()
        },
        &av1_bytes,
    );
    assert!(AvifParser::from_bytes(&cycle_iden).is_err());
}

#[test]
fn iovl_multi_layer_negative_offsets_alpha_fill_and_parity() {
    // Use two real alpha-capable and monochrome/color coded bitstreams extracted
    // from git-tracked fixtures:
    // - mono_5x3_8b_full.avif (5x3)
    // - ispe-1x1.avif (or alpha frame from colors-animated-8bpc-alpha-exif-xmp.avif)
    let src5 = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let p5 = AvifParser::from_bytes(&src5).unwrap();
    let av1_5x3 = p5.primary_data().unwrap().into_owned();
    let av1c_5x3 = p5.av1_config().cloned().unwrap();
    let px_5x3 = ManagedAvifDecoder::new(&src5, &DecoderConfig::new())
        .unwrap()
        .decode(&Unstoppable)
        .unwrap();

    // Extract a second distinct coded frame + alpha frame from colors-animated-8bpc-alpha-exif-xmp.avif
    let anim =
        std::fs::read("zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let av1_color = anim_p.primary_data().unwrap().into_owned();
    let av1_alpha = anim_p.alpha_data().unwrap().unwrap().into_owned();
    let av1c_color = anim_p.av1_config().cloned().unwrap();

    // Build an `iovl` (canvas 24x20) with 16-bit RGBA fill [10*257, 20*257, 30*257, 65535]:
    // - Layer 0 (item 2): `mono_5x3_8b_full` rotated 90 deg CCW -> becomes 3x5, placed at (-1, -2)
    //   (only x=1..3, y=2..5 i.e. 2x3 pixels land inside top-left (0..2, 0..3)!)
    // - Layer 1 (item 3 + auxl alpha item 4): `av1_color` at (10, 8) (clips bottom-right off canvas!)
    // Store `iovl` descriptor in `idat`!
    let fill = [10u16 * 257, 20u16 * 257, 30u16 * 257, u16::MAX];
    let iovl_desc = iovl_descriptor(0, fill, 24, 20, &[(-1, -2), (10, 8)]);

    let mut mdat_buf = Vec::new();
    let off_5x3 = 0u64;
    mdat_buf.extend_from_slice(&av1_5x3);
    let off_col = mdat_buf.len() as u64;
    mdat_buf.extend_from_slice(&av1_color);
    let off_alp = mdat_buf.len() as u64;
    mdat_buf.extend_from_slice(&av1_alpha);

    let avif_iovl = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(24, 20),              // 1
                    prop_colr_nclx(1, 13, 6, true), // 2
                    prop_ispe(5, 3),                // 3
                    prop_av1c(&av1c_5x3),           // 4
                    prop_irot(90),                  // 5
                    prop_ispe(150, 150),            // 6
                    prop_av1c(&av1c_color),         // 7
                    prop_auxc_alpha(),              // 8
                ],
                &[
                    (1, &[(1, false), (2, false)]),
                    (2, &[(3, false), (4, true), (5, true), (2, false)]),
                    (3, &[(6, false), (7, true), (2, false)]),
                    (4, &[(6, false), (8, true)]),
                ],
            );
            let iref = iref_box(&[
                iref_single(b"dimg", 1, &[2, 3]),
                iref_single(b"auxl", 4, &[3]),
            ]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off + off_5x3, av1_5x3.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off + off_col, av1_color.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off + off_alp, av1_alpha.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iovl"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &mdat_buf,
    );

    let (rav_px, rav_info) = ManagedAvifDecoder::new(&avif_iovl, &DecoderConfig::new())
        .unwrap()
        .decode_full(&Unstoppable)
        .unwrap();
    assert_eq!((rav_info.width, rav_info.height), (24, 20));
    assert!(rav_info.has_alpha);

    // Verify exposed canvas fill pixel at (5, 0) equals [10, 20, 30, 255].
    let view = rav_px.as_view();
    assert_eq!(&view.row(0)[5 * 4..6 * 4], &[10, 20, 30, 255]);

    // Verify rotated & clipped Layer 0 pixels at (0..2, 0..3) against manually rotated px_5x3.
    let rot_5x3 =
        zenpixels_convert::apply_orientation(&px_5x3.as_view(), zencodec::Orientation::Rotate270)
            .unwrap();
    let rview = rot_5x3.as_view();
    for y in 0..3u32 {
        for x in 0..2u32 {
            let src_rgb = &rview.row(y + 2)[(x as usize + 1) * 3..(x as usize + 2) * 3];
            let got_rgba = &view.row(y)[x as usize * 4..(x as usize + 1) * 4];
            assert_eq!(got_rgba, &[src_rgb[0], src_rgb[1], src_rgb[2], 255]);
        }
    }

    // All 5 zencodec paths must match ManagedAvifDecoder 0-bit identically.
    let (w, h, _, all_bytes) = assert_all_paths_identical(
        &avif_iovl,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "iovl_composite",
    );
    assert_eq!((w, h), (24, 20));
    assert_eq!(
        all_bytes,
        rav_px.as_view().to_contiguous_bytes().unwrap().as_ref()
    );

    #[cfg(feature = "zenav1-aom")]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        let (_, _, _, aom_bytes) = assert_all_paths_identical(
            &avif_iovl,
            DecodeBackend::Zenav1Aom,
            OrientationHint::Preserve,
            "iovl_composite_aom",
        );
        assert_eq!(aom_bytes, all_bytes);

        #[derive(Clone, Default)]
        struct OverlayPulse(std::sync::Arc<AtomicU64>);
        impl enough::Stop for OverlayPulse {
            fn check(&self) -> std::result::Result<(), enough::StopReason> {
                Ok(())
            }
        }
        impl zencodec::how_far::Report for OverlayPulse {
            fn advance(&self, completed: u64) {
                self.0.fetch_add(completed, Ordering::Relaxed);
            }
        }
        impl zencodec::how_far::ChildPulse for OverlayPulse {
            fn finish(
                self: Box<Self>,
                _outcome: zencodec::how_far::Outcome,
            ) -> std::result::Result<(), zencodec::how_far::PlanError> {
                Ok(())
            }
        }
        impl zencodec::how_far::Pulse for OverlayPulse {
            fn split(
                &self,
                _execution: zencodec::how_far::Execution,
                parts: &[zencodec::how_far::PhaseSpec<'_>],
            ) -> std::result::Result<Vec<zencodec::how_far::Child<'_>>, zencodec::how_far::PlanError>
            {
                zencodec::how_far::PhaseSpec::validate_split(parts)?;
                Ok(parts
                    .iter()
                    .map(|_| zencodec::how_far::Child::new(self.clone()))
                    .collect())
            }
            fn set_total(
                &self,
                _total: zencodec::how_far::Total,
            ) -> std::result::Result<(), zencodec::how_far::PlanError> {
                Ok(())
            }
            fn share(
                &self,
            ) -> std::result::Result<zencodec::SharedPulse, zencodec::how_far::PlanError>
            {
                Ok(zencodec::SharedPulse::new(self.clone()))
            }
        }

        let count = std::sync::Arc::new(AtomicU64::new(0));
        let pulse = zencodec::SharedPulse::new(OverlayPulse(std::sync::Arc::clone(&count)));
        let mut cfg = AvifDecoderConfig::new();
        *cfg.inner_mut() = DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom);
        let out = cfg
            .job()
            .with_pulse(pulse)
            .decoder(std::borrow::Cow::Borrowed(&avif_iovl), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!((out.width(), out.height()), (24, 20));
        assert!(
            count.load(Ordering::Relaxed) > 0,
            "AOM iovl overlay decode must report non-zero progress"
        );
    }
}

// ============================================================================
// Deliverable 6 Tests: a1lx / lsel / a1op progressive layered AVIF
// ============================================================================

#[test]
fn a1op_operating_point_and_lsel_real_vectors() {
    // 1. quebec_3layer_op2.avif has a1op=2, lsel=0xFFFF, ispe=360x182 (layer 0).
    let quebec = std::fs::read("zenavif-parse/av1-avif/testFiles/Xiph/quebec_3layer_op2.avif")
        .expect("quebec fixture");
    let q_dec = ManagedAvifDecoder::new(&quebec, &DecoderConfig::new()).unwrap();
    let q_info = q_dec.probe_info().unwrap();
    assert_eq!((q_info.width, q_info.height), (360, 182));

    let (w, h, _, _) = assert_all_paths_identical(
        &quebec,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "quebec_op2",
    );
    assert_eq!((w, h), (360, 182));

    #[cfg(feature = "zenav1-aom")]
    {
        let err = ManagedAvifDecoder::new(
            &quebec,
            &DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom),
        )
        .unwrap()
        .decode(&Unstoppable)
        .unwrap_err();
        assert!(
            matches!(err.error(), zenavif::Error::Unsupported(_)),
            "expected Unsupported for a1op > 0 on Zenav1Aom, got {:?}",
            err.error()
        );
    }

    // 2. animals_00_multilayer_a1op_lsel.avif has a1op=0, lsel=1 (2048x1536).
    let animals = std::fs::read(
        "zenavif-parse/av1-avif/testFiles/Apple/multilayer_examples/animals_00_multilayer_a1op_lsel.avif",
    )
    .expect("animals fixture");
    let mut a_dec = ManagedAvifDecoder::new(&animals, &DecoderConfig::new()).unwrap();
    let (apx, ainfo) = a_dec.decode_full(&Unstoppable).unwrap();
    assert_eq!((ainfo.width, ainfo.height), (2048, 1536));
    assert_eq!((apx.width(), apx.height()), (2048, 1536));
}

#[test]
fn a1lx_plus_lsel_truncates_read_bytes_on_sparse_and_coro_paths() {
    // Synthesize a progressive multi-layer AV1 item payload by concatenating:
    //   layer 0: valid 5x3 AV1 keyframe OBU (`mono_5x3_8b_full`)
    //   layer 1: padded trailing OBU bytes (say 8192 bytes of trailing layer 1)
    // Declare `a1lx = [layer0_len, 0, 0]` and `lsel = 0`.
    // Sparse seekable and coroutine decoders MUST read <= layer0_len bytes from mdat
    // (skipping layer 1!) and decode layer 0 bit-identically on BOTH backends!
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let base_p = AvifParser::from_bytes(&base).unwrap();
    let layer0 = base_p.primary_data().unwrap().into_owned();
    let av1c = base_p.av1_config().cloned().unwrap();
    let (_, _, _, expected) = assert_all_paths_identical(
        &base,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "a1lx_base",
    );

    let mut progressive_mdat = layer0.clone();
    progressive_mdat.resize(layer0.len() + 8192, 0xA5);

    let avif_prog = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(5, 3),                               // 1
                    prop_av1c(&av1c),                              // 2
                    prop_colr_nclx(1, 13, 6, true),                // 3
                    prop_a1lx([layer0.len() as u32, 0, 0], false), // 4
                    prop_lsel(0),                                  // 5
                ],
                &[(
                    1,
                    &[(1, false), (2, true), (3, false), (4, false), (5, true)],
                )],
            );
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 1,
                method: 0,
                extents: vec![(0, mdat_off, progressive_mdat.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01")]),
                iloc,
                props,
            ]
            .concat()
        },
        &progressive_mdat,
    );

    // Find mdat start to distinguish header reads from mdat payload reads.
    let mdat_pos = avif_prog.windows(4).position(|w| w == b"mdat").unwrap() as u64 - 4;
    let spy_seek = SpyReadAt::new(avif_prog.clone());
    let mut shim_seek = ReadAtShim(spy_seek.clone());
    let mut sink = CollectSink::new();
    AvifDecoderConfig::new()
        .job()
        .push_decoder_from_source(&mut shim_seek, &mut sink, &[])
        .expect("seekable progressive decode");
    assert_eq!(sink.bytes(), expected.as_slice());

    // Bytes read inside mdat payload (excluding 8-byte mdat box header) must equal layer0.len()!
    let mdat_payload_start = mdat_pos + 8;
    let mdat_bytes_read: u64 = spy_seek
        .ranges()
        .iter()
        .filter(|r| r.end > mdat_payload_start)
        .map(|r| r.end.saturating_sub(r.start.max(mdat_payload_start)))
        .sum();
    assert_eq!(
        mdat_bytes_read,
        layer0.len() as u64,
        "a1lx+lsel=0 should read only layer 0 ({} bytes), not trailing layer 1",
        layer0.len()
    );

    // Controlled sans-I/O coroutine must ALSO skip layer 1 bytes!
    let mut spy_coro = SpyReadAt::new(avif_prog.clone());
    let mut sink_coro = CollectSink::new();
    let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&[], budget)
        .expect("coro open");
    let mut policy_dec = PolicyDecoder::new(ctrl, PolicySet::new());
    drive_from_read_at(
        &mut policy_dec,
        &mut spy_coro,
        &mut sink_coro,
        None,
        DriveOptions::default(),
    )
    .expect("coro progressive decode");
    assert_eq!(sink_coro.bytes(), expected.as_slice());
    let coro_mdat_bytes_read: u64 = spy_coro
        .ranges()
        .iter()
        .filter(|r| r.end > mdat_payload_start)
        .map(|r| r.end.saturating_sub(r.start.max(mdat_payload_start)))
        .sum();
    assert!(
        coro_mdat_bytes_read <= layer0.len() as u64 + 64,
        "coro a1lx+lsel=0 should avoid trailing 8KB layer 1, read {} mdat payload bytes (layer0={})",
        coro_mdat_bytes_read,
        layer0.len()
    );

    // Also verify all 5 decode paths match expected pixels on Rav1dSafe and Zenav1Aom!
    let (_, _, _, rav_b) = assert_all_paths_identical(
        &avif_prog,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "a1lx_lsel0",
    );
    assert_eq!(rav_b.as_slice(), expected.as_slice());

    #[cfg(feature = "zenav1-aom")]
    {
        let (_, _, _, aom_b) = assert_all_paths_identical(
            &avif_prog,
            DecodeBackend::Zenav1Aom,
            OrientationHint::Preserve,
            "a1lx_lsel0_aom",
        );
        assert_eq!(aom_b.as_slice(), expected.as_slice());
    }
}

// ============================================================================
// Deliverable 7 Tests: Seekable streaming moov / mdat animation decode
// ============================================================================

#[test]
fn seekable_streaming_animation_parity_and_on_demand_reads() {
    for path in [
        "zenavif-parse/tests/colors-animated-8bpc.avif",
        "zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif",
    ] {
        let data = std::fs::read(path).unwrap();
        let mdat_header_pos = data.windows(4).position(|w| w == b"mdat").unwrap() as u64 - 4;
        let mdat_payload_start = mdat_header_pos + 8;

        // First verify SeekableAnimationParser::new itself reads ZERO bytes inside mdat!
        let spy_parse = SpyReadSeek::new(data.clone());
        let _sp = zenavif_parse::SeekableAnimationParser::new(
            spy_parse.clone(),
            &zenavif_parse::DecodeConfig::default(),
            &Unstoppable,
        )
        .unwrap();
        let parser_mdat_reads: u64 = spy_parse
            .ranges()
            .iter()
            .filter(|r| r.end > mdat_payload_start)
            .map(|r| r.end - r.start.max(mdat_payload_start))
            .sum();
        assert_eq!(
            parser_mdat_reads, 0,
            "{path}: SeekableAnimationParser::new must read 0 bytes from mdat"
        );

        // Buffered ground truth.
        let mut buf_dec = AnimationDecoder::new(&data, &DecoderConfig::new()).unwrap();
        let spy = SpyReadSeek::new(data.clone());
        let mut seek_dec =
            AnimationDecoder::from_reader(spy.clone(), &DecoderConfig::new()).unwrap();

        assert_eq!(seek_dec.info().frame_count, buf_dec.info().frame_count);
        assert_eq!(seek_dec.info().loop_count, buf_dec.info().loop_count);
        assert_eq!(seek_dec.info().has_alpha, buf_dec.info().has_alpha);
        assert_eq!(seek_dec.info().exif, buf_dec.info().exif);
        assert_eq!(seek_dec.info().xmp, buf_dec.info().xmp);

        // Construction from_reader must NOT read mdat frame payloads (only optional mdat exif/xmp sidecars)!
        let mdat_reads_on_open: u64 = spy
            .ranges()
            .iter()
            .filter(|r| r.end > mdat_payload_start)
            .map(|r| r.end - r.start.max(mdat_payload_start))
            .sum();
        let sidecar_upper_bound = seek_dec
            .info()
            .exif
            .as_ref()
            .map_or(0, |v| v.len() as u64 + 10)
            + seek_dec.info().xmp.as_ref().map_or(0, |v| v.len() as u64);
        assert!(
            mdat_reads_on_open <= sidecar_upper_bound,
            "{path}: from_reader must not read mdat frame payloads up front (read {mdat_reads_on_open}, sidecar bound {sidecar_upper_bound})"
        );

        let mut frame_idx = 0usize;
        loop {
            spy.clear_log();
            let bf = buf_dec.next_frame(&Unstoppable).unwrap();
            let sf = seek_dec.next_frame(&Unstoppable).unwrap();
            match (bf, sf) {
                (None, None) => break,
                (Some(b), Some(s)) => {
                    assert_eq!(
                        s.duration_ms, b.duration_ms,
                        "{path} frame {frame_idx} duration"
                    );
                    assert_eq!(
                        s.pixels.as_view().to_contiguous_bytes().unwrap(),
                        b.pixels.as_view().to_contiguous_bytes().unwrap(),
                        "{path} frame {frame_idx} pixels"
                    );
                    let frame_bytes_read: u64 = spy.ranges().iter().map(|r| r.end - r.start).sum();
                    assert!(
                        frame_bytes_read > 0 && frame_bytes_read < (data.len() as u64) / 2,
                        "{path} frame {frame_idx} should read only one frame incrementally, read {frame_bytes_read} / {}",
                        data.len()
                    );
                    frame_idx += 1;
                }
                _ => panic!("{path}: frame count mismatch at {frame_idx}"),
            }
        }
        assert!(frame_idx > 1);

        // Also test AvifDecodeJob::animation_frame_decoder_from_reader zencodec adapter!
        let spy_job = SpyReadSeek::new(data.clone());
        let cfg = AvifDecoderConfig::new();
        let mut buf_codec = cfg
            .clone()
            .job()
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .unwrap();
        let mut seek_codec = cfg
            .job()
            .animation_frame_decoder_from_reader(spy_job.clone(), &[])
            .unwrap();

        use zencodec::decode::AnimationFrameDecoder as _;
        let mut ci = 0usize;
        while let Some(bf) = buf_codec.render_next_frame(None).unwrap() {
            let sf = seek_codec
                .render_next_frame(None)
                .unwrap()
                .expect("seek codec missing frame");
            assert_eq!(sf.duration(), bf.duration());
            assert_eq!(
                sf.pixels().to_contiguous_bytes().unwrap(),
                bf.pixels().to_contiguous_bytes().unwrap(),
                "{path} codec frame {ci} diverged"
            );
            ci += 1;
        }
        assert!(seek_codec.render_next_frame(None).unwrap().is_none());
    }
}

#[cfg(feature = "zenav1-aom")]
#[test]
fn seekable_streaming_animation_zenav1_aom_all_intra_and_inter_refusal() {
    use zenavif_serialize::animated::{AnimFrame, AnimatedImage};

    // 1. All-intra animation synthesized from distinct real keyframes
    let f0_bytes = AvifParser::from_bytes(
        &std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap(),
    )
    .unwrap()
    .primary_data()
    .unwrap()
    .into_owned();
    let f1_bytes = f0_bytes.clone();

    let seq_header = &f0_bytes[2..18];
    let anim_img = AnimatedImage::new();
    let avis_bytes = anim_img
        .try_serialize(
            5,
            3,
            &[
                AnimFrame::new(&f0_bytes, 40).with_sync(true),
                AnimFrame::new(&f1_bytes, 60).with_sync(true),
            ],
            seq_header,
            None,
        )
        .unwrap();

    let spy = SpyReadSeek::new(avis_bytes.clone());
    let mut aom_dec = AnimationDecoder::from_reader(
        spy.clone(),
        &DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom),
    )
    .unwrap();
    let mut rav_dec =
        AnimationDecoder::from_reader(Cursor::new(avis_bytes.clone()), &DecoderConfig::new())
            .unwrap();

    for i in 0..2 {
        let af = aom_dec.next_frame(&Unstoppable).unwrap().unwrap();
        let rf = rav_dec.next_frame(&Unstoppable).unwrap().unwrap();
        assert_eq!(af.duration_ms, rf.duration_ms, "frame {i} duration");
        assert_eq!(
            af.pixels.as_view().to_contiguous_bytes().unwrap(),
            rf.pixels.as_view().to_contiguous_bytes().unwrap(),
            "all-intra seekable Zenav1Aom frame {i} parity"
        );
    }
    assert!(aom_dec.next_frame(&Unstoppable).unwrap().is_none());

    // 2. Inter-predicted animation on seekable Zenav1Aom must fail cleanly with Error::Unsupported
    let inter_avis = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let mut aom_inter = AnimationDecoder::from_reader(
        Cursor::new(inter_avis),
        &DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom),
    )
    .unwrap();
    // Frame 0 is sync keyframe -> succeeds; frame 1 is non-sync inter frame -> Unsupported.
    assert!(aom_inter.next_frame(&Unstoppable).unwrap().is_some());
    let err = aom_inter.next_frame(&Unstoppable).unwrap_err();
    assert!(
        matches!(err.error(), zenavif::Error::Unsupported(_)),
        "expected Error::Unsupported for inter frame on streaming Zenav1Aom, got {:?}",
        err.error()
    );
}

#[test]
fn a1lx_lsel_non_consecutive_spatial_ids() {
    // Synthesize a 2-layer AV1 item with non-consecutive spatial IDs [1, 2]
    // (no spatial_id 0):
    //   layer slot 0 (spatial_id = 1): TD + SeqHdr + Frame(sid=1, 5x3) -> X bytes
    //   layer slot 1 (spatial_id = 2): trailing 4096 bytes (or Frame(sid=2))
    // Declare `a1lx = [X, 0, 0]` and `lsel = 1`.
    // Sparse/coro decoders MUST read only X bytes from mdat and decode spatial_id = 1
    // identically across all 5 zencodec paths on BOTH Rav1dSafe and Zenav1Aom!
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let base_p = AvifParser::from_bytes(&base).unwrap();
    let base_primary = base_p.primary_data().unwrap().into_owned();
    let av1c = base_p.av1_config().cloned().unwrap();
    let (_, _, _, expected) = assert_all_paths_identical(
        &base,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "non_consec_base",
    );

    // Build TD + SeqHdr + Frame(spatial_id = 1)
    let td_seq = &base_primary[..9];
    let frame_raw = &base_primary[9..];
    let b0 = frame_raw[0];
    let mut layer_sid1 = Vec::new();
    layer_sid1.extend_from_slice(td_seq);
    layer_sid1.push(b0 | 0x04); // obu_extension_flag = 1
    layer_sid1.push(0x08); // spatial_id = 1, temporal_id = 0
    layer_sid1.extend_from_slice(&frame_raw[1..]);

    let mut mdat_prog = layer_sid1.clone();
    // Append a trailing spatial_id = 2 Frame OBU + 4096 padding bytes.
    mdat_prog.push(b0 | 0x04);
    mdat_prog.push(0x10); // spatial_id = 2
    mdat_prog.extend_from_slice(&frame_raw[1..]);
    mdat_prog.resize(mdat_prog.len() + 4096, 0x5A);

    let avif_prog = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(5, 3),                                   // 1
                    prop_av1c(&av1c),                                  // 2
                    prop_colr_nclx(1, 13, 6, true),                    // 3
                    prop_a1lx([layer_sid1.len() as u32, 0, 0], false), // 4
                    prop_lsel(1),                                      // 5 (spatial_id 1)
                ],
                &[(
                    1,
                    &[(1, false), (2, true), (3, false), (4, false), (5, true)],
                )],
            );
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 1,
                method: 0,
                extents: vec![(0, mdat_off, mdat_prog.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01")]),
                iloc,
                props,
            ]
            .concat()
        },
        &mdat_prog,
    );

    let mdat_pos = avif_prog.windows(4).position(|w| w == b"mdat").unwrap() as u64 - 4;
    let mdat_payload_start = mdat_pos + 8;

    let spy_seek = SpyReadAt::new(avif_prog.clone());
    let mut shim_seek = ReadAtShim(spy_seek.clone());
    let mut sink = CollectSink::new();
    AvifDecoderConfig::new()
        .job()
        .push_decoder_from_source(&mut shim_seek, &mut sink, &[])
        .expect("seekable non-consecutive spatial_id decode");
    assert_eq!(sink.bytes(), expected.as_slice());

    let mdat_bytes_read: u64 = spy_seek
        .ranges()
        .iter()
        .filter(|r| r.end > mdat_payload_start)
        .map(|r| r.end.saturating_sub(r.start.max(mdat_payload_start)))
        .sum();
    assert_eq!(
        mdat_bytes_read,
        layer_sid1.len() as u64,
        "a1lx=[X,0,0] + lsel=1 on spatial IDs [1,2] must read only X ({}) bytes",
        layer_sid1.len()
    );

    let mut spy_coro = SpyReadAt::new(avif_prog.clone());
    let mut sink_coro = CollectSink::new();
    let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&[], budget)
        .unwrap();
    let mut policy_dec = PolicyDecoder::new(ctrl, PolicySet::new());
    drive_from_read_at(
        &mut policy_dec,
        &mut spy_coro,
        &mut sink_coro,
        None,
        DriveOptions::default(),
    )
    .unwrap();
    assert_eq!(sink_coro.bytes(), expected.as_slice());
    let coro_mdat_bytes_read: u64 = spy_coro
        .ranges()
        .iter()
        .filter(|r| r.end > mdat_payload_start)
        .map(|r| r.end.saturating_sub(r.start.max(mdat_payload_start)))
        .sum();
    assert!(
        coro_mdat_bytes_read <= layer_sid1.len() as u64 + 64,
        "coro must skip trailing spatial_id=2 bytes, read {coro_mdat_bytes_read}"
    );

    let (_, _, _, rav_b) = assert_all_paths_identical(
        &avif_prog,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "non_consec_rav1d",
    );
    assert_eq!(rav_b.as_slice(), expected.as_slice());

    #[cfg(feature = "zenav1-aom")]
    {
        let (_, _, _, aom_b) = assert_all_paths_identical(
            &avif_prog,
            DecodeBackend::Zenav1Aom,
            OrientationHint::Preserve,
            "non_consec_aom",
        );
        assert_eq!(aom_b.as_slice(), expected.as_slice());
    }

    // Also test Rav1dSafe WITHOUT `a1lx` when both valid frames [sid=1, sid=2] are present.
    let mut mdat_no_a1lx = layer_sid1.clone();
    mdat_no_a1lx.push(b0 | 0x04);
    mdat_no_a1lx.push(0x10);
    mdat_no_a1lx.extend_from_slice(&frame_raw[1..]);
    let avif_no_a1lx = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(5, 3),                // 1
                    prop_av1c(&av1c),               // 2
                    prop_colr_nclx(1, 13, 6, true), // 3
                    prop_lsel(1),                   // 4
                ],
                &[(1, &[(1, false), (2, true), (3, false), (4, true)])],
            );
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 1,
                method: 0,
                extents: vec![(0, mdat_off, mdat_no_a1lx.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01")]),
                iloc,
                props,
            ]
            .concat()
        },
        &mdat_no_a1lx,
    );
    let (_, _, _, rav_no_a1lx) = assert_all_paths_identical(
        &avif_no_a1lx,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "non_consec_no_a1lx",
    );
    assert_eq!(rav_no_a1lx.as_slice(), expected.as_slice());
}

#[test]
fn grid_with_rotated_iden_pre_transform_and_outer_clap() {
    // Build a 2x2 grid of 5x3 monochrome tiles -> raw grid 10x6.
    // Wrap grid (item 3) in inner `iden` (item 2) with `irot(90)` -> 6x10.
    // Wrap item 2 in outer `iden` (item 1, pitm=1) with `clap` 4x8 at (1, 1).
    // Note: height=8 EXCEEDS raw grid height=6! Any code resolving outer `clap`
    // against raw 10x6 instead of post-iden 6x10 will fail with InvalidParameters.
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let base_p = AvifParser::from_bytes(&base).unwrap();
    let tile_bytes = base_p.primary_data().unwrap().into_owned();
    let av1c = base_p.av1_config().cloned().unwrap();
    let tile_px = ManagedAvifDecoder::new(&base, &DecoderConfig::new())
        .unwrap()
        .decode(&Unstoppable)
        .unwrap();

    // Expected pixels: stitch 2x2 tiles -> 10x6, rotate 90 CCW (Orientation::Rotate270) -> 6x10,
    // then crop [0..4) x [0..8) -> 4x8.
    let tview = tile_px.as_view();
    let mut raw_grid = vec![0u8; 10 * 6 * 3];
    for r in 0..2usize {
        for c in 0..2usize {
            for y in 0..3usize {
                for x in 0..5usize {
                    let src = &tview.row(y as u32)[x * 3..(x + 1) * 3];
                    let dst_off = ((r * 3 + y) * 10 + (c * 5 + x)) * 3;
                    raw_grid[dst_off..dst_off + 3].copy_from_slice(src);
                }
            }
        }
    }
    let raw_buf = zenpixels::PixelBuf::from_bytes(raw_grid, 10, 6, PixelFormat::RGB8_SRGB).unwrap();
    let rot_buf =
        zenpixels_convert::apply_orientation(&raw_buf.as_view(), zencodec::Orientation::Rotate270)
            .unwrap();
    assert_eq!((rot_buf.width(), rot_buf.height()), (6, 10));
    let rot_view = rot_buf.as_view();
    let mut expected_4x8 = Vec::with_capacity(4 * 8 * 3);
    for y in 0..8u32 {
        expected_4x8.extend_from_slice(&rot_view.row(y)[0..12]);
    }

    // `grid` descriptor: version=0, flags=0, rows_minus_1=1 (2), cols_minus_1=1 (2), 10x6
    let grid_desc: Vec<u8> = vec![0, 0, 1, 1, 0, 10, 0, 6];
    let mut mdat_buf = Vec::new();
    let mut tile_offs = Vec::new();
    for _ in 0..4 {
        let off = mdat_buf.len() as u64;
        mdat_buf.extend_from_slice(&tile_bytes);
        tile_offs.push(off);
    }

    // `clap` for 4x8 at (x=0, y=0) on 6x10 (even origin for any chroma subsampling):
    // x = (6 - 4)/2 + horiz_off = 1 + (-1) = 0
    // y = (10 - 8)/2 + vert_off = 1 + (-1) = 0
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(4, 8),                     // 1: item 1
                    prop_ispe(6, 10),                    // 2: item 2
                    prop_ispe(10, 6),                    // 3: item 3 (grid)
                    prop_ispe(5, 3),                     // 4: tiles
                    prop_av1c(&av1c),                    // 5
                    prop_colr_nclx(1, 13, 6, true),      // 6
                    prop_irot(90),                       // 7
                    prop_clap(4, 1, 8, 1, -1, 1, -1, 1), // 8
                ],
                &[
                    (1, &[(1, false), (6, false), (8, true)]),
                    (2, &[(2, false), (6, false), (7, true)]),
                    (3, &[(3, false), (6, false)]),
                    (4, &[(4, false), (5, true), (6, false)]),
                    (5, &[(4, false), (5, true), (6, false)]),
                    (6, &[(4, false), (5, true), (6, false)]),
                    (7, &[(4, false), (5, true), (6, false)]),
                ],
            );
            let iref = iref_box(&[
                iref_single(b"dimg", 1, &[2]),
                iref_single(b"dimg", 2, &[3]),
                iref_single(b"dimg", 3, &[4, 5, 6, 7]),
            ]);
            let mut specs = vec![IlocItemSpec {
                item_id: 3,
                method: 1,
                extents: vec![(0, 0, grid_desc.len() as u64)],
            }];
            for (idx, off) in tile_offs.iter().enumerate() {
                specs.push(IlocItemSpec {
                    item_id: (4 + idx) as u16,
                    method: 0,
                    extents: vec![(0, mdat_off + *off, tile_bytes.len() as u64)],
                });
            }
            let iloc = iloc_v1_u32(&specs);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iden"),
                    infe_v2(2, b"iden"),
                    infe_v2(3, b"grid"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                    infe_v2(6, b"av01"),
                    infe_v2(7, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &mdat_buf,
    );

    let (w, h, _, rav_bytes) = assert_all_paths_identical(
        &avif,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "grid_iden_clap",
    );
    assert_eq!((w, h), (4, 8));
    assert_eq!(rav_bytes, expected_4x8);

    // ManagedAvifDecoder direct parity
    let (m_px, m_info) = ManagedAvifDecoder::new(&avif, &DecoderConfig::new())
        .unwrap()
        .decode_full(&Unstoppable)
        .unwrap();
    assert_eq!((m_info.width, m_info.height), (4, 8));
    assert_eq!(
        m_px.as_view().to_contiguous_bytes().unwrap().as_ref(),
        expected_4x8.as_slice()
    );

    #[cfg(feature = "zenav1-aom")]
    {
        let (aw, ah, _, aom_bytes) = assert_all_paths_identical(
            &avif,
            DecodeBackend::Zenav1Aom,
            OrientationHint::Preserve,
            "grid_iden_clap_aom",
        );
        assert_eq!((aw, ah), (4, 8));
        assert_eq!(aom_bytes, expected_4x8);
    }

    // Verify crop_hint through rotated iden + outer clap produces exact pixels inside the hint rect.
    let mut sink = CollectSink::new();
    let mut shim = ReadAtShim(SpyReadAt::new(avif.clone()));
    let crop_info = AvifDecoderConfig::new()
        .job()
        .with_crop_hint(zenpixels::PixelRect::new(0, 0, 2, 3))
        .push_decoder_from_source(&mut shim, &mut sink, &[])
        .expect("crop_hint over rotated iden grid + outer clap");
    assert_eq!((crop_info.width, crop_info.height), (4, 8));
    for y in 0..3usize {
        assert_eq!(
            &sink.bytes()[y * 12..y * 12 + 6],
            &expected_4x8[y * 12..y * 12 + 6]
        );
    }

    #[cfg(feature = "unsafe-asm")]
    {
        let mut ffi = zenavif::AvifDecoder::new(&avif, &DecoderConfig::new()).unwrap();
        assert_eq!((ffi.info().width, ffi.info().height), (4, 8));
        let ffi_px = ffi.decode(&Unstoppable).unwrap();
        assert_eq!((ffi_px.width(), ffi_px.height()), (4, 8));
        assert_eq!(
            ffi_px.as_view().to_contiguous_bytes().unwrap().as_ref(),
            expected_4x8.as_slice()
        );
    }
}

#[test]
fn iovl_off_canvas_culling_and_incremental_compositing_memory_cap() {
    // 150x150 canvas (67,500 bytes RGB8) + 5 on-canvas 150x150 layers + 1 off-canvas 150x150 layer.
    // Canvas + 1 layer = 135,000 bytes; 5 buffered layers + canvas = 405,000 bytes.
    // With max_memory_bytes = 200_000, incremental compositing succeeds and the off-canvas
    // layer at (1000, 1000) reads 0 bytes from mdat.
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let frame0 = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    // Put the off-canvas layer at the end of mdat so we can track reads into its range.
    let mut mdat_buf = Vec::new();
    mdat_buf.extend_from_slice(&frame0);
    let off_canvas_start = mdat_buf.len() as u64;
    mdat_buf.extend_from_slice(&frame0);
    let off_canvas_end = mdat_buf.len() as u64;

    let iovl_desc = iovl_descriptor(
        0,
        [10 * 257, 20 * 257, 30 * 257, u16::MAX],
        150,
        150,
        &[(0, 0), (10, 10), (20, 20), (30, 30), (40, 40), (1000, 1000)],
    );

    let avif_iovl = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(150, 150),            // 1
                    prop_av1c(&av1c),               // 2
                    prop_colr_nclx(1, 13, 6, true), // 3
                ],
                &[
                    (1, &[(1, false), (3, false)]),
                    (2, &[(1, false), (2, true), (3, false)]),
                    (3, &[(1, false), (2, true), (3, false)]),
                    (4, &[(1, false), (2, true), (3, false)]),
                    (5, &[(1, false), (2, true), (3, false)]),
                    (6, &[(1, false), (2, true), (3, false)]),
                    (7, &[(1, false), (2, true), (3, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3, 4, 5, 6, 7])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 6,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 7,
                    method: 0,
                    extents: vec![(
                        0,
                        mdat_off + off_canvas_start,
                        off_canvas_end - off_canvas_start,
                    )],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iovl"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                    infe_v2(6, b"av01"),
                    infe_v2(7, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &mdat_buf,
    );

    let mdat_pos = avif_iovl.windows(4).position(|w| w == b"mdat").unwrap() as u64 - 4;
    let off_abs_start = mdat_pos + 8 + off_canvas_start;
    let off_abs_end = mdat_pos + 8 + off_canvas_end;

    // 1. Tight budget: fits canvas (67.5KB) + 1 layer (67.5KB) = 135KB < 200KB, would fail if
    //    all 5-6 layers were buffered simultaneously.
    let tight_limits = zencodec::ResourceLimits::default().with_max_memory(200_000);

    let spy_seek = SpyReadAt::new(avif_iovl.clone());
    let mut shim = ReadAtShim(spy_seek.clone());
    let mut sink_seek = CollectSink::new();
    let info = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_limits)
        .push_decoder_from_source(&mut shim, &mut sink_seek, &[])
        .expect("seekable iovl succeeds under canvas + 1 layer memory budget");
    assert_eq!((info.width, info.height), (150, 150));

    let off_canvas_reads: u64 = spy_seek
        .ranges()
        .iter()
        .filter(|r| r.end > off_abs_start && r.start < off_abs_end)
        .map(|r| r.end.min(off_abs_end) - r.start.max(off_abs_start))
        .sum();
    assert_eq!(
        off_canvas_reads, 0,
        "off-canvas iovl layer must not be read from mdat"
    );

    let mut spy_coro = SpyReadAt::new(avif_iovl.clone());
    let mut sink_coro = CollectSink::new();
    let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_limits)
        .dyn_controlled_decoder(&[], budget)
        .unwrap();
    let mut policy_dec = PolicyDecoder::new(ctrl, PolicySet::new());
    drive_from_read_at(
        &mut policy_dec,
        &mut spy_coro,
        &mut sink_coro,
        None,
        DriveOptions::default(),
    )
    .expect("coro iovl succeeds under canvas + 1 layer memory budget");
    assert_eq!(sink_coro.bytes(), sink_seek.bytes());

    let coro_off_reads: u64 = spy_coro
        .ranges()
        .iter()
        .filter(|r| r.end > off_abs_start && r.start < off_abs_end)
        .map(|r| r.end.min(off_abs_end) - r.start.max(off_abs_start))
        .sum();
    assert_eq!(
        coro_off_reads, 0,
        "coro off-canvas iovl layer must not be read from mdat"
    );

    // 2. Budget below canvas + 1 layer (100KB < 135KB) must reject cleanly.
    let too_small = zencodec::ResourceLimits::default().with_max_memory(100_000);
    let mut shim_fail = ReadAtShim(SpyReadAt::new(avif_iovl));
    let mut sink_fail = CollectSink::new();
    let err = AvifDecoderConfig::new()
        .job()
        .with_limits(too_small)
        .push_decoder_from_source(&mut shim_fail, &mut sink_fail, &[])
        .unwrap_err();
    use zencodec::CodecErrorExt as _;
    assert_eq!(
        err.error_category(),
        Some(zencodec::ErrorCategory::Resource(
            zencodec::errors::ResourceError::Limits(zencodec::errors::LimitKind::Memory)
        )),
        "expected memory ResourceLimit for canvas + 1 layer overflow, got {err:?}"
    );
}

#[test]
fn seekable_animation_enforces_max_input_bytes_before_scanning() {
    let data = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let limits = zencodec::ResourceLimits::default().with_max_input_bytes((data.len() - 1) as u64);
    let err = AvifDecoderConfig::new()
        .job()
        .with_limits(limits)
        .animation_frame_decoder_from_reader(Cursor::new(data), &[])
        .err()
        .expect("max_input_bytes exceeded must fail");
    assert_eq!(
        err.error().category(),
        zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
            zencodec::errors::LimitKind::InputSize
        )),
        "expected Resource(Limits(InputSize)) error, got {:?}",
        err.error().category()
    );
}

#[cfg(feature = "zenav1-aom")]
#[test]
fn seekable_streaming_animation_zenav1_aom_trailing_obu_without_size_field() {
    use zenavif_serialize::animated::{AnimFrame, AnimatedImage};

    let base_primary = AvifParser::from_bytes(
        &std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap(),
    )
    .unwrap()
    .primary_data()
    .unwrap()
    .into_owned();
    // base_primary: TD(0..2) + SeqHdr(2..9) + Frame(9..44, b0=0x32 has_size=1, leb128=0x21)
    let seq_header = &base_primary[2..9];

    // Frame 0: TD + SeqHdr(has_size=1) + Frame(has_size=0)
    let mut f0_no_size = Vec::new();
    f0_no_size.extend_from_slice(&base_primary[..9]);
    f0_no_size.push(base_primary[9] & !0x02); // clear obu_has_size_field
    f0_no_size.extend_from_slice(&base_primary[11..]);

    // Frame 1: Frame(has_size=0) only (relies on cached_seq_obu + size patching)
    let mut f1_no_size = Vec::new();
    f1_no_size.push(base_primary[9] & !0x02);
    f1_no_size.extend_from_slice(&base_primary[11..]);

    let avis_bytes = AnimatedImage::new()
        .try_serialize(
            5,
            3,
            &[
                AnimFrame::new(&f0_no_size, 40).with_sync(true),
                AnimFrame::new(&f1_no_size, 60).with_sync(true),
            ],
            seq_header,
            None,
        )
        .unwrap();

    // 1. Seekable (`from_reader`) AOM vs Rav1dSafe
    let mut aom_seek = AnimationDecoder::from_reader(
        Cursor::new(avis_bytes.clone()),
        &DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom),
    )
    .unwrap();
    let mut rav_seek =
        AnimationDecoder::from_reader(Cursor::new(avis_bytes.clone()), &DecoderConfig::new())
            .unwrap();

    // 2. Buffered (`new`) AOM vs Rav1dSafe
    let mut aom_buf = AnimationDecoder::new(
        &avis_bytes,
        &DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom),
    )
    .unwrap();
    let mut rav_buf = AnimationDecoder::new(&avis_bytes, &DecoderConfig::new()).unwrap();

    for i in 0..2 {
        let af_s = aom_seek.next_frame(&Unstoppable).unwrap().unwrap();
        let rf_s = rav_seek.next_frame(&Unstoppable).unwrap().unwrap();
        let af_b = aom_buf.next_frame(&Unstoppable).unwrap().unwrap();
        let rf_b = rav_buf.next_frame(&Unstoppable).unwrap().unwrap();
        assert_eq!(
            af_s.duration_ms, rf_s.duration_ms,
            "seekable frame {i} duration"
        );
        assert_eq!(
            af_b.duration_ms, rf_b.duration_ms,
            "buffered frame {i} duration"
        );
        let rf_bytes = rf_s.pixels.as_view().to_contiguous_bytes().unwrap();
        assert_eq!(
            af_s.pixels.as_view().to_contiguous_bytes().unwrap(),
            rf_bytes,
            "seekable trailing OBU without has_size_field frame {i} parity"
        );
        assert_eq!(
            af_b.pixels.as_view().to_contiguous_bytes().unwrap(),
            rf_bytes,
            "buffered trailing OBU without has_size_field frame {i} parity"
        );
    }
    assert!(aom_seek.next_frame(&Unstoppable).unwrap().is_none());
    assert!(aom_buf.next_frame(&Unstoppable).unwrap().is_none());
}

#[test]
fn a1op_excluding_spatial_0_preserves_a1lx_ordinal_for_lsel_1() {
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let frame0 = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    // Reference decoded pixels of frame0 (150x150).
    let expected = ManagedAvifDecoder::new(&anim, &DecoderConfig::new())
        .unwrap()
        .decode(&Unstoppable)
        .unwrap()
        .as_view()
        .to_contiguous_bytes()
        .unwrap()
        .into_owned();

    // Build a 3-layer temporal unit:
    //   layer 0 (sid=0): TD + 2-op SeqHdr (op1 idc=0x0601 excludes sid=0) + Frame(sid=0)
    //   layer 1 (sid=1): Frame(sid=1)
    //   layer 2 (sid=2): Frame(sid=2) + 4096 trailing padding bytes
    let seq_2op: [u8; 18] = [
        0x0A, 0x10, 0x00, 0x10, 0x00, 0x03, 0x00, 0x81, 0xDE, 0x56, 0x54, 0xDA, 0xF9, 0x10, 0x10,
        0xD0, 0x68, 0x40,
    ];
    let frame_raw = &frame0[18..];
    let mut layer0 = vec![0x12, 0x00];
    layer0.extend_from_slice(&seq_2op);
    layer0.push(frame_raw[0] | 0x04);
    layer0.push(0x00); // spatial_id = 0
    layer0.extend_from_slice(&frame_raw[1..]);

    let mut layer1 = Vec::new();
    layer1.push(frame_raw[0] | 0x04);
    layer1.push(0x08); // spatial_id = 1
    layer1.extend_from_slice(&frame_raw[1..]);

    let mut mdat_payload = Vec::new();
    mdat_payload.extend_from_slice(&layer0);
    mdat_payload.extend_from_slice(&layer1);
    let prefix_01_len = mdat_payload.len();
    mdat_payload.push(frame_raw[0] | 0x04);
    mdat_payload.push(0x10); // spatial_id = 2
    mdat_payload.extend_from_slice(&frame_raw[1..]);
    mdat_payload.resize(mdat_payload.len() + 4096, 0xA5);

    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(150, 150),                                             // 1
                    prop_av1c(&av1c),                                                // 2
                    prop_colr_nclx(1, 13, 6, true),                                  // 3
                    prop_a1op(1),                                                    // 4
                    prop_a1lx([layer0.len() as u32, layer1.len() as u32, 0], false), // 5
                    prop_lsel(1),                                                    // 6
                ],
                &[(
                    1,
                    &[
                        (1, false),
                        (2, true),
                        (3, false),
                        (4, true),
                        (5, false),
                        (6, true),
                    ],
                )],
            );
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 1,
                method: 0,
                extents: vec![(0, mdat_off, mdat_payload.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01")]),
                iloc,
                props,
            ]
            .concat()
        },
        &mdat_payload,
    );

    let mdat_pos = avif.windows(4).position(|w| w == b"mdat").unwrap() as u64 - 4;
    let mdat_payload_start = mdat_pos + 8;

    let spy_seek = SpyReadAt::new(avif.clone());
    let mut shim_seek = ReadAtShim(spy_seek.clone());
    let mut sink = CollectSink::new();
    AvifDecoderConfig::new()
        .job()
        .push_decoder_from_source(&mut shim_seek, &mut sink, &[])
        .expect("a1op=1 + lsel=1 + a1lx must decode layer 1 cleanly");
    assert_eq!(sink.bytes(), expected.as_slice());

    let max_mdat_end = spy_seek
        .ranges()
        .iter()
        .filter(|r| r.end > mdat_payload_start)
        .map(|r| r.end)
        .max()
        .unwrap_or(0);
    assert_eq!(
        max_mdat_end,
        mdat_payload_start + prefix_01_len as u64,
        "a1op excluding sid=0 must stop at end of layer 1 ({prefix_01_len}), never reading layer 2"
    );

    let (_, _, _, rav_b) = assert_all_paths_identical(
        &avif,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "a1op1_lsel1",
    );
    assert_eq!(rav_b.as_slice(), expected.as_slice());
}

#[test]
fn iovl_enforces_max_memory_bytes_across_buffered_and_sparse_paths() {
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let frame0 = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    // Case 1: Non-grid 150x150 layer (67,500 B uncropped) cropped via `clap` to 10x10 (300 B)
    // on a 100x100 canvas (30,000 B).
    // Limit = 50,000 B: > canvas + cropped (30,300 B), < canvas + uncropped (97,500 B).
    let iovl_cropped = iovl_descriptor(0, [0, 0, 0, u16::MAX], 100, 100, &[(0, 0)]);
    let avif_cropped = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_cropped);
            let props = iprp_box(
                &[
                    prop_ispe(100, 100),                 // 1 (iovl canvas)
                    prop_ispe(150, 150),                 // 2 (layer uncropped)
                    prop_av1c(&av1c),                    // 3
                    prop_colr_nclx(1, 13, 6, true),      // 4
                    prop_clap(10, 1, 10, 1, 0, 1, 0, 1), // 5 (crop 150x150 -> 10x10)
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false), (5, true)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_cropped.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"iovl"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &frame0,
    );

    let tight_cap = zencodec::ResourceLimits::default().with_max_memory(50_000);
    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));

    // Buffered decode
    let err_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_cap)
        .decoder(Cow::Borrowed(&avif_cropped), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_buf.error().category(), expected_cat);

    // Buffered streaming decode
    let err_stream = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_cap)
        .streaming_decoder(Cow::Borrowed(&avif_cropped), &[])
        .err()
        .expect("buffered streaming cropped iovl must enforce max_memory_bytes");
    assert_eq!(err_stream.error().category(), expected_cat);

    // Seekable push
    use zencodec::CodecErrorExt as _;
    let mut shim = ReadAtShim(SpyReadAt::new(avif_cropped.clone()));
    let mut sink = CollectSink::new();
    let err_seek = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_cap)
        .push_decoder_from_source(&mut shim, &mut sink, &[])
        .unwrap_err();
    assert_eq!(err_seek.error_category(), Some(expected_cat));

    // Coroutine incremental
    let mut inc = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_cap)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif_cropped.clone());
    let mut sink_inc = CollectSink::new();
    let err_inc = drive_from_read_at(
        &mut *inc,
        &mut src_inc,
        &mut sink_inc,
        None,
        DriveOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err_inc.error_category(), Some(expected_cat));

    // Case 2: 2x2 grid layer (each tile 150x150 = 67.5KB, stitched 300x300 = 270KB)
    // cropped via `clap` to 10x10 on 100x100 canvas (30KB).
    // - At cap = 250,000 B (< canvas 30KB + stitched 270KB): MUST fail across all paths.
    // - At cap = 400,000 B (> canvas 30KB + stitched 270KB + 1 tile 67.5KB = 367.5KB,
    //   but < canvas 30KB + stitched 270KB + 4 tiles 270KB = 570KB): MUST SUCCEED across all paths!
    let iovl_grid = iovl_descriptor(0, [0, 0, 0, u16::MAX], 100, 100, &[(0, 0)]);
    let grid_desc = grid_descriptor(2, 2, 300, 300);
    let mut idat_all = Vec::new();
    let iovl_off = 0u64;
    idat_all.extend_from_slice(&iovl_grid);
    let grid_off = idat_all.len() as u64;
    idat_all.extend_from_slice(&grid_desc);

    let avif_grid_iovl = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &idat_all);
            let props = iprp_box(
                &[
                    prop_ispe(100, 100),                 // 1 (iovl)
                    prop_ispe(300, 300),                 // 2 (grid)
                    prop_ispe(150, 150),                 // 3 (tile)
                    prop_av1c(&av1c),                    // 4
                    prop_colr_nclx(1, 13, 6, true),      // 5
                    prop_clap(12, 1, 12, 1, 0, 1, 0, 1), // 6 (grid clap 300x300 -> 12x12 at even 144,144)
                ],
                &[
                    (1, &[(1, false), (5, false)]),
                    (2, &[(2, false), (5, false), (6, true)]),
                    (3, &[(3, false), (4, true), (5, false)]),
                    (4, &[(3, false), (4, true), (5, false)]),
                    (5, &[(3, false), (4, true), (5, false)]),
                    (6, &[(3, false), (4, true), (5, false)]),
                ],
            );
            let iref = iref_box(&[
                iref_single(b"dimg", 1, &[2]),
                iref_single(b"dimg", 2, &[3, 4, 5, 6]),
            ]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, iovl_off, iovl_grid.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 1,
                    extents: vec![(0, grid_off, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 6,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iovl"),
                    infe_v2(2, b"grid"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                    infe_v2(6, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &frame0,
    );

    let grid_too_tight = zencodec::ResourceLimits::default().with_max_memory(250_000);
    let err_g_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(grid_too_tight)
        .decoder(Cow::Borrowed(&avif_grid_iovl), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_g_buf.error().category(), expected_cat);

    let mut shim_g = ReadAtShim(SpyReadAt::new(avif_grid_iovl.clone()));
    let mut sink_g = CollectSink::new();
    let err_g_seek = AvifDecoderConfig::new()
        .job()
        .with_limits(grid_too_tight)
        .push_decoder_from_source(&mut shim_g, &mut sink_g, &[])
        .unwrap_err();
    assert_eq!(err_g_seek.error_category(), Some(expected_cat));

    // At 400,000 B (fits canvas + stitched + 1 tile, rejects if all 4 tiles retained):
    let grid_streaming_fit = zencodec::ResourceLimits::default().with_max_memory(400_000);
    AvifDecoderConfig::new()
        .job()
        .with_limits(grid_streaming_fit)
        .decoder(Cow::Borrowed(&avif_grid_iovl), &[])
        .unwrap()
        .decode()
        .expect("buffered grid iovl should stream tiles without retaining all 4 simultaneously");
    let mut shim_ok = ReadAtShim(SpyReadAt::new(avif_grid_iovl.clone()));
    let mut sink_ok = CollectSink::new();
    AvifDecoderConfig::new()
        .job()
        .with_limits(grid_streaming_fit)
        .push_decoder_from_source(&mut shim_ok, &mut sink_ok, &[])
        .expect("seekable grid iovl should stream tiles under canvas + stitched + 1 tile budget");
    let mut inc_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(grid_streaming_fit)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_ok = SpyReadAt::new(avif_grid_iovl);
    let mut sink_inc_ok = CollectSink::new();
    drive_from_read_at(
        &mut *inc_ok,
        &mut src_ok,
        &mut sink_inc_ok,
        None,
        DriveOptions::default(),
    )
    .expect("coro grid iovl should stream tiles under canvas + stitched + 1 tile budget");
}

#[test]
fn rotated_90_grid_with_crop_hint_preserves_source_tiles() {
    // 3x2 grid of 150x150 tiles -> stored 450x300.
    // With irot=90° CCW (Rotate270) or 270° CCW (Rotate90), baked display dims are 300x450.
    // Pass a source-coordinate crop_hint at x=310..440, y=50..180 (note x > display_width 300!).
    // Before the fix, GridCropPlan clamped rect.x to display_width (300) and omitted all tiles,
    // leaving the baked region zero-filled.
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let tile_payload = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();
    let grid_desc = grid_descriptor(2, 3, 450, 300);

    for irot_angle in [90u16, 270] {
        let avif = assemble_avif_with_mdat(
            |mdat_off| {
                let idat_box = plain_box(b"idat", &grid_desc);
                let props = iprp_box(
                    &[
                        prop_ispe(450, 300),            // 1 (grid)
                        prop_ispe(150, 150),            // 2 (tile)
                        prop_av1c(&av1c),               // 3
                        prop_colr_nclx(1, 13, 6, true), // 4
                        prop_irot(irot_angle),          // 5
                    ],
                    &[
                        (1, &[(1, false), (4, false), (5, true)]),
                        (2, &[(2, false), (3, true), (4, false)]),
                        (3, &[(2, false), (3, true), (4, false)]),
                        (4, &[(2, false), (3, true), (4, false)]),
                        (5, &[(2, false), (3, true), (4, false)]),
                        (6, &[(2, false), (3, true), (4, false)]),
                        (7, &[(2, false), (3, true), (4, false)]),
                    ],
                );
                let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3, 4, 5, 6, 7])]);
                let iloc = iloc_v1_u32(&[
                    IlocItemSpec {
                        item_id: 1,
                        method: 1,
                        extents: vec![(0, 0, grid_desc.len() as u64)],
                    },
                    IlocItemSpec {
                        item_id: 2,
                        method: 0,
                        extents: vec![(0, mdat_off, tile_payload.len() as u64)],
                    },
                    IlocItemSpec {
                        item_id: 3,
                        method: 0,
                        extents: vec![(0, mdat_off, tile_payload.len() as u64)],
                    },
                    IlocItemSpec {
                        item_id: 4,
                        method: 0,
                        extents: vec![(0, mdat_off, tile_payload.len() as u64)],
                    },
                    IlocItemSpec {
                        item_id: 5,
                        method: 0,
                        extents: vec![(0, mdat_off, tile_payload.len() as u64)],
                    },
                    IlocItemSpec {
                        item_id: 6,
                        method: 0,
                        extents: vec![(0, mdat_off, tile_payload.len() as u64)],
                    },
                    IlocItemSpec {
                        item_id: 7,
                        method: 0,
                        extents: vec![(0, mdat_off, tile_payload.len() as u64)],
                    },
                ]);
                [
                    hdlr_pict(),
                    pitm_v0(1),
                    iinf_v0(&[
                        infe_v2(1, b"grid"),
                        infe_v2(2, b"av01"),
                        infe_v2(3, b"av01"),
                        infe_v2(4, b"av01"),
                        infe_v2(5, b"av01"),
                        infe_v2(6, b"av01"),
                        infe_v2(7, b"av01"),
                    ]),
                    iref,
                    iloc,
                    props,
                    idat_box,
                ]
                .concat()
            },
            &tile_payload,
        );

        let full = AvifDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::Correct)
            .decoder(Cow::Borrowed(&avif), &[])
            .unwrap()
            .decode()
            .unwrap()
            .into_buffer();
        assert_eq!((full.width(), full.height()), (300, 450));

        // Source-space rect [310..440) x [50..180) inside 450x300:
        let src_rect = zenpixels::PixelRect::new(310, 50, 130, 130);
        // Forward mapping into baked 300x450 display space:
        let (dx0, dy0, dx1, dy1) = if irot_angle == 90 {
            // Rotate270 (90 CCW): (sx, sy) -> (sy, 450 - 1 - sx)
            (50u32, 450 - 440, 180u32, 450 - 310)
        } else {
            // Rotate90 (270 CCW / 90 CW): (sx, sy) -> (300 - 1 - sy, sx)
            (300 - 180, 310u32, 300 - 50, 440u32)
        };

        // Seekable
        let mut shim = ReadAtShim(SpyReadAt::new(avif.clone()));
        let mut sink = CollectSink::new();
        let info = AvifDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::Correct)
            .with_crop_hint(src_rect)
            .push_decoder_from_source(&mut shim, &mut sink, &[])
            .unwrap();
        assert_eq!((info.width, info.height), (300, 450));

        let bpp = full.format().layout().bytes_per_pixel();
        let full_view = full.as_view();
        let culled = sink.bytes();
        for y in dy0..dy1 {
            let full_row = full_view.row(y);
            let off = y as usize * 300 * bpp;
            assert_eq!(
                &culled[off + dx0 as usize * bpp..off + dx1 as usize * bpp],
                &full_row[dx0 as usize * bpp..dx1 as usize * bpp],
                "irot={irot_angle}: seekable parity mismatch at y={y}"
            );
        }

        // Coroutine incremental
        let mut inc = AvifDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::Correct)
            .with_crop_hint(src_rect)
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut src_inc = SpyReadAt::new(avif);
        let mut sink_inc = CollectSink::new();
        drive_from_read_at(
            &mut *inc,
            &mut src_inc,
            &mut sink_inc,
            None,
            DriveOptions::default(),
        )
        .unwrap();
        assert_eq!(sink_inc.bytes(), culled);
    }
}

#[test]
fn method2_open_ended_file_extent_cannot_escape_enclosing_mdat_end() {
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let base_p = AvifParser::from_bytes(&base).unwrap();
    let primary = base_p.primary_data().unwrap().into_owned();
    let av1c = base_p.av1_config().cloned().unwrap();

    // Put the real primary payload in mdat #1 (truncated by 1 byte short of full length),
    // and put the missing trailing byte in a second box (`free`) right after mdat #1.
    // Item 2 (method=0, extent_length=0 -> open-ended) starts at mdat #1 payload start;
    // Item 1 (primary, method=2) slices [0..primary.len()] from Item 2.
    // Because Item 2 is bounded by mdat #1's end (primary.len() - 1), BOTH buffered
    // AvifParser and sparse/seekable decoders MUST reject Item 1 instead of escaping
    // past mdat #1's end into the trailing `free` box!
    let mut mdat1_body = primary[..primary.len() - 1].to_vec();
    let trailing_free = plain_box(b"free", &[primary[primary.len() - 1]; 32]);
    let mut tail_boxes = Vec::new();
    tail_boxes.append(&mut mdat1_body);

    let mut avif = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(5, 3),                // 1
                    prop_av1c(&av1c),               // 2
                    prop_colr_nclx(1, 13, 6, true), // 3
                ],
                &[(1, &[(1, false), (2, true), (3, false)])],
            );
            let iref = iref_box(&[iref_single(b"iloc", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 2,
                    extents: vec![(1, 0, primary.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, 0)], // open-ended (`extent_length == 0`)
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
            ]
            .concat()
        },
        &tail_boxes,
    );
    avif.extend_from_slice(&trailing_free);

    // Buffered parser rejects escaping mdat #1.
    assert!(
        AvifParser::from_bytes(&avif).is_err(),
        "buffered parser must reject method-2 slice escaping enclosing mdat end"
    );

    // Seekable / sparse decoder also rejects escaping mdat #1.
    let mut shim = ReadAtShim(SpyReadAt::new(avif.clone()));
    let mut sink = CollectSink::new();
    assert!(
        AvifDecoderConfig::new()
            .job()
            .push_decoder_from_source(&mut shim, &mut sink, &[])
            .is_err(),
        "seekable decoder must reject method-2 slice escaping enclosing mdat end"
    );

    // Coroutine incremental decoder also rejects escaping mdat #1.
    let mut inc = AvifDecoderConfig::new()
        .job()
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif);
    let mut sink_inc = CollectSink::new();
    assert!(
        drive_from_read_at(
            &mut *inc,
            &mut src_inc,
            &mut sink_inc,
            None,
            DriveOptions::default(),
        )
        .is_err(),
        "coro decoder must reject method-2 slice escaping enclosing mdat end"
    );
}

// ============================================================================
// Round-3 Hardening Regression Tests
// ============================================================================

#[test]
fn iovl_12bit_prefer_8bit_and_irot_clap_enforces_peak_max_memory_bytes() {
    let anim =
        std::fs::read("zenavif-parse/tests/colors-animated-12bpc-keyframes-0-2-3.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let frame0 = anim_p.frame(0).unwrap().data.into_owned();
    let av1_meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(&frame0).unwrap();
    assert_eq!(av1_meta.bit_depth, 12);
    assert_eq!(
        (
            av1_meta.max_frame_width.get(),
            av1_meta.max_frame_height.get()
        ),
        (64, 64)
    );
    let av1c = zenavif_parse::AV1Config {
        profile: av1_meta.seq_profile,
        level: 0,
        tier: 0,
        bit_depth: av1_meta.bit_depth,
        monochrome: av1_meta.monochrome,
        chroma_subsampling_x: 1,
        chroma_subsampling_y: 1,
        chroma_sample_position: 0,
    };

    // 48x48 canvas + 64x64 12-bit layer with irot(90) + clap(48x48).
    // With prefer_8bit = true:
    //   canvas = 48*48*3 = 6,912 B
    //   12-bit conversion allocates 16-bit (64*64*6 = 24,576 B) + 8-bit downscale (12,288 B)
    //   live simultaneously with canvas -> peak = 43,776 B.
    //   At cap = 35,000 B (> old 19,200 B / 31,488 B, < 43,776 B), MUST reject!
    //   At cap = 48,000 B (>= 43,776 B), MUST succeed!
    // With prefer_8bit = false (16-bit output):
    //   canvas = 48*48*6 = 13,824 B, 16-bit layer = 24,576 B, irot duplicate = 24,576 B
    //   -> peak = 62,976 B.
    //   At cap = 45,000 B (> 13,824 + 24,576 = 38,400 B, < 62,976 B), MUST reject!
    let iovl_desc = iovl_descriptor(0, [0, 0, 0, u16::MAX], 48, 48, &[(0, 0)]);
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(48, 48),                   // 1 (iovl)
                    prop_ispe(64, 64),                   // 2 (layer)
                    prop_av1c(&av1c),                    // 3
                    prop_colr_nclx(1, 13, 6, true),      // 4
                    prop_irot(90),                       // 5
                    prop_clap(48, 1, 48, 1, 0, 1, 0, 1), // 6
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (
                        2,
                        &[(2, false), (3, true), (4, false), (5, true), (6, true)],
                    ),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"iovl"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &frame0,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let tight_8bit = zencodec::ResourceLimits::default().with_max_memory(35_000);
    let roomy_8bit = zencodec::ResourceLimits::default().with_max_memory(48_000);
    let tight_16bit = zencodec::ResourceLimits::default().with_max_memory(45_000);

    let mut cfg_8bit = AvifDecoderConfig::new();
    *cfg_8bit.inner_mut() = cfg_8bit.inner().clone().prefer_8bit(true);
    let mut cfg_16bit = AvifDecoderConfig::new();
    *cfg_16bit.inner_mut() = cfg_16bit.inner().clone().prefer_8bit(false);

    // prefer_8bit = true at 180,000 B -> reject across all paths
    let err_buf = cfg_8bit
        .clone()
        .job()
        .with_limits(tight_8bit)
        .decoder(Cow::Borrowed(&avif), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_buf.error().category(), expected_cat);

    let err_stream = cfg_8bit
        .clone()
        .job()
        .with_limits(tight_8bit)
        .streaming_decoder(Cow::Borrowed(&avif), &[])
        .err()
        .expect("streaming prefer_8bit 12-bit iovl must reject below 16+8 peak");
    assert_eq!(err_stream.error().category(), expected_cat);

    use zencodec::CodecErrorExt as _;
    let mut shim = ReadAtShim(SpyReadAt::new(avif.clone()));
    let mut sink = CollectSink::new();
    let err_seek = cfg_8bit
        .clone()
        .job()
        .with_limits(tight_8bit)
        .push_decoder_from_source(&mut shim, &mut sink, &[])
        .unwrap_err();
    assert_eq!(err_seek.error_category(), Some(expected_cat));

    let mut inc = cfg_8bit
        .clone()
        .job()
        .with_limits(tight_8bit)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif.clone());
    let mut sink_inc = CollectSink::new();
    let err_inc = drive_from_read_at(
        &mut *inc,
        &mut src_inc,
        &mut sink_inc,
        None,
        DriveOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err_inc.error_category(), Some(expected_cat));

    // prefer_8bit = true at 250,000 B -> succeed
    cfg_8bit
        .job()
        .with_limits(roomy_8bit)
        .decoder(Cow::Borrowed(&avif), &[])
        .unwrap()
        .decode()
        .unwrap();

    // prefer_8bit = false at 220,000 B -> reject due to 16-bit + irot duplicate peak (330,000 B)
    let err_16 = cfg_16bit
        .clone()
        .job()
        .with_limits(tight_16bit)
        .decoder(Cow::Borrowed(&avif), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_16.error().category(), expected_cat);

    let mut shim16 = ReadAtShim(SpyReadAt::new(avif.clone()));
    let mut sink16 = CollectSink::new();
    let err_seek16 = cfg_16bit
        .job()
        .with_limits(tight_16bit)
        .push_decoder_from_source(&mut shim16, &mut sink16, &[])
        .unwrap_err();
    assert_eq!(err_seek16.error_category(), Some(expected_cat));
}

#[test]
fn grid_overlay_and_grid_precheck_decoded_tile_dimensions_before_converting() {
    // 1x1 grid claiming 10x10 output/ispe, but coded tile 0 decodes to 150x150 (67,500 B).
    // With max_memory_bytes = 10,000 B (> 10x10 300 B, < 150x150 67,500 B),
    // precheck_decoded_tile must reject BEFORE converting tile 0 to RGB!
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let tile_150 = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    let iovl_desc = iovl_descriptor(0, [0, 0, 0, u16::MAX], 10, 10, &[(0, 0)]);
    let grid_desc = grid_descriptor(1, 1, 10, 10);
    let mut idat_all = Vec::new();
    idat_all.extend_from_slice(&iovl_desc);
    let grid_off = idat_all.len() as u64;
    idat_all.extend_from_slice(&grid_desc);

    let avif_iovl_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &idat_all);
            let props = iprp_box(
                &[
                    prop_ispe(10, 10),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (3, false)]),
                    (2, &[(1, false), (3, false)]),
                    (3, &[(1, false), (2, true), (3, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2]), iref_single(b"dimg", 2, &[3])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 1,
                    extents: vec![(0, grid_off, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_150.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iovl"),
                    infe_v2(2, b"grid"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_150,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let cap = zencodec::ResourceLimits::default().with_max_memory(10_000);

    let err_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(cap)
        .decoder(Cow::Borrowed(&avif_iovl_grid), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_buf.error().category(), expected_cat);

    let err_stream = AvifDecoderConfig::new()
        .job()
        .with_limits(cap)
        .streaming_decoder(Cow::Borrowed(&avif_iovl_grid), &[])
        .err()
        .expect("streaming overlay grid must reject oversized tile 0");
    assert_eq!(err_stream.error().category(), expected_cat);

    use zencodec::CodecErrorExt as _;
    let mut shim = ReadAtShim(SpyReadAt::new(avif_iovl_grid.clone()));
    let mut sink = CollectSink::new();
    let err_seek = AvifDecoderConfig::new()
        .job()
        .with_limits(cap)
        .push_decoder_from_source(&mut shim, &mut sink, &[])
        .unwrap_err();
    assert_eq!(err_seek.error_category(), Some(expected_cat));

    let mut inc = AvifDecoderConfig::new()
        .job()
        .with_limits(cap)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif_iovl_grid);
    let mut sink_inc = CollectSink::new();
    let err_inc = drive_from_read_at(
        &mut *inc,
        &mut src_inc,
        &mut sink_inc,
        None,
        DriveOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err_inc.error_category(), Some(expected_cat));

    // Also test standalone 1x1 grid with lying 10x10 ispe and 150x150 coded tile 0.
    let avif_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(10, 10),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (3, false)]),
                    (2, &[(1, false), (2, true), (3, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_150.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"grid"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_150,
    );

    let err_grid = AvifDecoderConfig::new()
        .job()
        .with_limits(cap)
        .decoder(Cow::Borrowed(&avif_grid), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_grid.error().category(), expected_cat);
}

#[test]
fn sparse_rejects_nested_method2_out_of_bounds_to_end_subslice() {
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let base_p = AvifParser::from_bytes(&base).unwrap();
    let primary = base_p.primary_data().unwrap().into_owned();
    let av1c = base_p.av1_config().cloned().unwrap();

    // mdat #1 holds `primary.len() - 1` bytes, followed by a `free` box.
    // Item 3 (method=0) is open-ended ToEnd inside mdat #1.
    // Item 2 (method=2) slices `0..primary.len()` from Item 3 (exceeds mdat #1 end!).
    // Item 1 (`pitm`, method=2) narrows Item 2 to `0..16` (fits inside mdat #1 if Item 2's
    // length were erased!). Both buffered and sparse/seekable/coro must reject!
    let mdat1_body = primary[..primary.len() - 1].to_vec();
    let trailing_free = plain_box(b"free", &[primary[primary.len() - 1]; 32]);

    let mut avif = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(5, 3),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[(1, &[(1, false), (2, true), (3, false)])],
            );
            let iref = iref_box(&[iref_single(b"iloc", 1, &[2]), iref_single(b"iloc", 2, &[3])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 2,
                    extents: vec![(1, 0, 16)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 2,
                    extents: vec![(1, 0, primary.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, 0)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"av01"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
            ]
            .concat()
        },
        &mdat1_body,
    );
    avif.extend_from_slice(&trailing_free);

    assert!(
        AvifParser::from_bytes(&avif).is_err(),
        "buffered parser must reject nested method-2 subslice escaping mdat #1"
    );

    let mut shim = ReadAtShim(SpyReadAt::new(avif.clone()));
    let mut sink = CollectSink::new();
    assert!(
        AvifDecoderConfig::new()
            .job()
            .push_decoder_from_source(&mut shim, &mut sink, &[])
            .is_err(),
        "seekable decoder must reject nested method-2 subslice escaping mdat #1"
    );

    let mut inc = AvifDecoderConfig::new()
        .job()
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif);
    let mut sink_inc = CollectSink::new();
    assert!(
        drive_from_read_at(
            &mut *inc,
            &mut src_inc,
            &mut sink_inc,
            None,
            DriveOptions::default(),
        )
        .is_err(),
        "coro decoder must reject nested method-2 subslice escaping mdat #1"
    );
}

#[cfg(feature = "zenav1-aom")]
#[test]
fn zenav1_aom_operating_point_0_selects_higher_independent_spatial_layer() {
    // Build a 2-layer AV1 payload using two real independent KEY_FRAMEs:
    // - Layer 0 (spatial_id=0): TD + SeqHdr + Frame(mono_5x3, sid=0)
    // - Layer 1 (spatial_id=1): Frame(colors-animated frame0 150x150, sid=1, with ext flag)
    // No higher layer exists above spatial_id=1.
    // With `a1op = 0`, `lsel = 1`, `a1lx = [layer0.len(), 0, 0]`:
    // Zenav1Aom must prune layer 0 and decode layer 1 cleanly across all paths!
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let base_p = AvifParser::from_bytes(&base).unwrap();
    let layer0_raw = base_p.primary_data().unwrap().into_owned();

    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let anim0 = anim_p.primary_data().unwrap().into_owned();
    let anim_av1c = anim_p.av1_config().cloned().unwrap();
    let (_, _, _, expected_layer1) = assert_all_paths_identical(
        &anim,
        DecodeBackend::Zenav1Aom,
        OrientationHint::Preserve,
        "aom_lsel1_ref",
    );

    // Extract the Frame OBU from `anim0` and tag it with `obu_extension_flag=1, spatial_id=1`.
    // In `anim0`, TD is [0x12, 0x00] (2 bytes), SeqHdr starts at byte 2 (len = 16: 0x0a, 0x0e, 14 bytes).
    // Let's walk OBUs cleanly to split SeqHdr vs Frame OBU.
    let mut pos = 0usize;
    let mut seq_obu = Vec::new();
    let mut frame1_obu = Vec::new();
    while pos < anim0.len() {
        let b0 = anim0[pos];
        let obu_type = (b0 >> 3) & 0x0F;
        let has_ext = (b0 & 0x04) != 0;
        let has_size = (b0 & 0x02) != 0;
        let mut cur = pos + 1 + usize::from(has_ext);
        let end = if has_size {
            let mut sz = 0usize;
            for i in 0..8u32 {
                let byte = anim0[cur];
                cur += 1;
                sz |= usize::from(byte & 0x7F) << (i * 7);
                if (byte & 0x80) == 0 {
                    break;
                }
            }
            cur + sz
        } else {
            anim0.len()
        };
        if obu_type == 1 {
            seq_obu.extend_from_slice(&anim0[pos..end]);
        } else if obu_type == 6 {
            // Re-encode Frame OBU with `obu_extension_flag=1, obu_has_size_field=1, spatial_id=1`
            let payload = &anim0[cur..end];
            frame1_obu.push((b0 & !0x04) | 0x06); // ext=1, size=1
            frame1_obu.push(1 << 3); // temporal_id=0, spatial_id=1
            let mut s = payload.len();
            loop {
                let mut byte = (s & 0x7F) as u8;
                s >>= 7;
                if s != 0 {
                    byte |= 0x80;
                }
                frame1_obu.push(byte);
                if s == 0 {
                    break;
                }
            }
            frame1_obu.extend_from_slice(payload);
        }
        pos = end;
    }
    assert!(!seq_obu.is_empty() && !frame1_obu.is_empty());

    // Build Layer 0 with SeqHdr + a valid spatial_id=0 Frame OBU matching `seq_obu`.
    let mut layer0 = vec![0x12, 0x00];
    layer0.extend_from_slice(&seq_obu);
    let mut p0 = 0usize;
    while p0 < anim0.len() {
        let b0 = anim0[p0];
        let obu_type = (b0 >> 3) & 0x0F;
        let has_ext = (b0 & 0x04) != 0;
        let has_size = (b0 & 0x02) != 0;
        let mut cur = p0 + 1 + usize::from(has_ext);
        let end = if has_size {
            let mut sz = 0usize;
            for i in 0..8u32 {
                let byte = anim0[cur];
                cur += 1;
                sz |= usize::from(byte & 0x7F) << (i * 7);
                if (byte & 0x80) == 0 {
                    break;
                }
            }
            cur + sz
        } else {
            anim0.len()
        };
        if obu_type == 6 {
            let payload = &anim0[cur..end];
            layer0.push((b0 & !0x04) | 0x06);
            layer0.push(0x00); // temporal_id=0, spatial_id=0
            let mut s = payload.len();
            loop {
                let mut byte = (s & 0x7F) as u8;
                s >>= 7;
                if s != 0 {
                    byte |= 0x80;
                }
                layer0.push(byte);
                if s == 0 {
                    break;
                }
            }
            layer0.extend_from_slice(payload);
        }
        p0 = end;
    }
    let _ = layer0_raw;

    let mut payload = layer0.clone();
    payload.extend_from_slice(&frame1_obu);

    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(150, 150),
                    prop_av1c(&anim_av1c),
                    prop_colr_nclx(1, 13, 6, true),
                    prop_a1op(0),
                    prop_lsel(1),
                    prop_a1lx([layer0.len() as u32, 0, 0], false),
                ],
                &[(
                    1,
                    &[
                        (1, false),
                        (2, true),
                        (3, false),
                        (4, true),
                        (5, true),
                        (6, false),
                    ],
                )],
            );
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 1,
                method: 0,
                extents: vec![(0, mdat_off, payload.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01")]),
                iloc,
                props,
            ]
            .concat()
        },
        &payload,
    );

    let (_, _, _, rav_px) = assert_all_paths_identical(
        &avif,
        DecodeBackend::Rav1dSafe,
        OrientationHint::Preserve,
        "rav_op0_lsel1",
    );
    assert_eq!(rav_px.as_slice(), expected_layer1.as_slice());

    let (_, _, _, aom_px) = assert_all_paths_identical(
        &avif,
        DecodeBackend::Zenav1Aom,
        OrientationHint::Preserve,
        "aom_op0_lsel1",
    );
    assert_eq!(aom_px.as_slice(), expected_layer1.as_slice());
}

#[cfg(feature = "zenav1-aom")]
#[test]
fn zenav1_aom_animation_rejects_oversized_obu_instead_of_consuming_next_sample() {
    let sample_valid: &[u8] = &[
        0x12, 0, 0x0a, 0x0e, 0, 0, 0, 3, 0xbc, 0xac, 0xa9, 0xb5, 0xf2, 0x20, 0x21, 0xa0, 0xd0,
        0x80, 0x32, 0x13, 0x10, 0, 0x83, 0x80, 0, 0, 0x80, 0, 0, 0, 0xeb, 0xc5, 0xa6, 0x2e, 0x0c,
        0x0d, 0xd1, 0x51, 0x40,
    ];
    // Sample 0 has valid seq/frame followed by a trailing OBU declaring size=100
    // (exceeding sample 0's end, so it would eat into sample 1 if appended raw).
    let mut sample0_overrun = sample_valid.to_vec();
    sample0_overrun.extend_from_slice(&[0x32, 100, 0xAA, 0xBB]);

    use zenavif_serialize::animated::{AnimFrame, AnimatedImage};
    let image = AnimatedImage::new();
    let avif = image
        .try_serialize(
            150,
            150,
            &[
                AnimFrame::new(&sample0_overrun, 10).with_sync(true),
                AnimFrame::new(sample_valid, 10).with_sync(true),
            ],
            &sample_valid[2..18],
            None,
        )
        .unwrap();

    let err = AnimationDecoder::new(
        &avif,
        &DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom),
    )
    .err()
    .expect("Zenav1Aom AnimationDecoder must reject OBU exceeding sample 0 bounds");
    assert!(
        matches!(err.error(), zenavif::Error::Malformed(_)),
        "expected Error::Malformed, got {:?}",
        err.error()
    );
}

#[test]
fn whole_image_grid_stitches_incrementally_under_tight_max_memory_bytes() {
    // 2x2 grid of 150x150 tiles (1 tile = 67,500 B, stitched = 270,000 B) wrapped in
    // a no-op `iden` item so seekable/incremental/controlled take the whole-image grid path.
    // Peak with incremental stitching = stitched + 1 tile = 337,500 B (vs 540,000 B retaining all 4).
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let tile_bytes = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    let grid_desc = grid_descriptor(2, 2, 300, 300);
    let avif_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(300, 300),            // 1
                    prop_ispe(150, 150),            // 2
                    prop_av1c(&av1c),               // 3
                    prop_colr_nclx(1, 13, 6, true), // 4
                    prop_irot(0), // 5 (ensures `pre_transforms` is non-empty -> whole-image grid path)
                ],
                &[
                    (1, &[(1, false), (4, false), (5, true)]),
                    (2, &[(1, false), (4, false), (5, true)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                    (6, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[
                iref_single(b"dimg", 1, &[2]),
                iref_single(b"dimg", 2, &[3, 4, 5, 6]),
            ]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 2,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 6,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iden"),
                    infe_v2(2, b"grid"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                    infe_v2(6, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let below_stitched = zencodec::ResourceLimits::default().with_max_memory(269_999);
    let exact_peak = zencodec::ResourceLimits::default().with_max_memory(337_500);

    // Below stitched (269,999 B) must fail cleanly across all paths.
    let err_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(below_stitched)
        .decoder(Cow::Borrowed(&avif_grid), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_buf.error().category(), expected_cat);

    use zencodec::CodecErrorExt as _;
    let mut shim_fail = ReadAtShim(SpyReadAt::new(avif_grid.clone()));
    let mut sink_fail = CollectSink::new();
    let err_seek = AvifDecoderConfig::new()
        .job()
        .with_limits(below_stitched)
        .push_decoder_from_source(&mut shim_fail, &mut sink_fail, &[])
        .unwrap_err();
    assert_eq!(err_seek.error_category(), Some(expected_cat));

    let mut inc_fail = AvifDecoderConfig::new()
        .job()
        .with_limits(below_stitched)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc_fail = SpyReadAt::new(avif_grid.clone());
    let mut sink_inc_fail = CollectSink::new();
    let err_inc = drive_from_read_at(
        &mut *inc_fail,
        &mut src_inc_fail,
        &mut sink_inc_fail,
        None,
        DriveOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err_inc.error_category(), Some(expected_cat));

    let budget_fail = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl_fail = AvifDecoderConfig::new()
        .job()
        .with_limits(below_stitched)
        .dyn_controlled_decoder(&[], budget_fail.clone())
        .unwrap();
    let mut pdec_fail = PolicyDecoder::new(ctrl_fail, PolicySet::new());
    let mut src_ctrl_fail = SliceReadAt::new(&avif_grid);
    let mut sink_ctrl_fail = CollectSink::new();
    let err_ctrl = drive_from_read_at(
        &mut pdec_fail,
        &mut src_ctrl_fail,
        &mut sink_ctrl_fail,
        None,
        DriveOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err_ctrl.error_category(), Some(expected_cat));
    drop(pdec_fail);
    assert_eq!(budget_fail.reserved_bytes(), 0);
    assert_eq!(budget_fail.reserved_objects(), 0);

    // At stitched + 1 tile (337,500 B), all 4 paths must succeed!
    AvifDecoderConfig::new()
        .job()
        .with_limits(exact_peak)
        .decoder(Cow::Borrowed(&avif_grid), &[])
        .unwrap()
        .decode()
        .expect("buffered grid must succeed at stitched + 1 tile");

    let mut shim_ok = ReadAtShim(SpyReadAt::new(avif_grid.clone()));
    let mut sink_ok = CollectSink::new();
    AvifDecoderConfig::new()
        .job()
        .with_limits(exact_peak)
        .push_decoder_from_source(&mut shim_ok, &mut sink_ok, &[])
        .expect("seekable whole-image grid must succeed at stitched + 1 tile");

    let mut inc_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_peak)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc_ok = SpyReadAt::new(avif_grid.clone());
    let mut sink_inc_ok = CollectSink::new();
    drive_from_read_at(
        &mut *inc_ok,
        &mut src_inc_ok,
        &mut sink_inc_ok,
        None,
        DriveOptions::default(),
    )
    .expect("incremental whole-image grid must succeed at stitched + 1 tile");

    let budget_ok = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_peak)
        .dyn_controlled_decoder(&[], budget_ok.clone())
        .unwrap();
    let mut pdec_ok = PolicyDecoder::new(ctrl_ok, PolicySet::new());
    let mut src_ctrl_ok = SliceReadAt::new(&avif_grid);
    let mut sink_ctrl_ok = CollectSink::new();
    drive_from_read_at(
        &mut pdec_ok,
        &mut src_ctrl_ok,
        &mut sink_ctrl_ok,
        None,
        DriveOptions::default(),
    )
    .expect("controlled whole-image grid must succeed at stitched + 1 tile");
    drop(pdec_ok);
    assert_eq!(budget_ok.reserved_bytes(), 0);
    assert_eq!(budget_ok.reserved_objects(), 0);
}

#[test]
fn iovl_outer_clap_and_irot_budget_post_composite_peak() {
    // Small 5x3 layer (45 B RGB8) composited onto a 200x200 RGB8 iovl canvas (120,000 B).
    // Layer compositing peaks at ~120,045 B, but post-composite outer transforms allocate
    // a second canvas raster while the 120,000 B canvas is live:
    // - Case A (`iden` with `irot=90` wrapping `iovl`, or outer `irot=90` + Correct): 240,000 B
    // - Case B (outer `clap` 160x160 on 200x200 `iovl`): 120,000 + 76,800 = 196,800 B
    let mono = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let mono_p = AvifParser::from_bytes(&mono).unwrap();
    let layer_data = mono_p.primary_data().unwrap().into_owned();
    let av1c = mono_p.av1_config().cloned().unwrap();
    let iovl_desc = iovl_descriptor(0, [0, 0, 0, u16::MAX], 200, 200, &[(0, 0)]);

    // Case A: `iden` (item 1, imir=0) -> `iden` (item 2, irot=90) -> `iovl` (item 3) -> `av01` (item 4)
    // Item 2 sits in `pre_transforms`, so all decoders execute `irot=90` post-composite.
    let avif_irot = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(200, 200),            // 1
                    prop_ispe(5, 3),                // 2
                    prop_av1c(&av1c),               // 3
                    prop_colr_nclx(1, 13, 6, true), // 4
                    prop_irot(90),                  // 5
                    prop_imir(0),                   // 6
                ],
                &[
                    (1, &[(1, false), (4, false), (6, true)]),
                    (2, &[(1, false), (4, false), (5, true)]),
                    (3, &[(1, false), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[
                iref_single(b"dimg", 1, &[2]),
                iref_single(b"dimg", 2, &[3]),
                iref_single(b"dimg", 3, &[4]),
            ]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 3,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, layer_data.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iden"),
                    infe_v2(2, b"iden"),
                    infe_v2(3, b"iovl"),
                    infe_v2(4, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &layer_data,
    );

    // Case C: `iovl` (item 1) with direct outer `irot=90` under OrientationHint::Correct
    let avif_outer_irot = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(200, 200),            // 1
                    prop_ispe(5, 3),                // 2
                    prop_av1c(&av1c),               // 3
                    prop_colr_nclx(1, 13, 6, true), // 4
                    prop_irot(90),                  // 5
                ],
                &[
                    (1, &[(1, false), (4, false), (5, true)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, layer_data.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"iovl"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &layer_data,
    );

    // Case B: `iovl` (item 1) with outer `clap` 160x160 -> `av01` (item 2)
    let avif_clap = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(200, 200),                   // 1
                    prop_ispe(5, 3),                       // 2
                    prop_av1c(&av1c),                      // 3
                    prop_colr_nclx(1, 13, 6, true),        // 4
                    prop_clap(160, 1, 160, 1, 0, 1, 0, 1), // 5
                ],
                &[
                    (1, &[(1, false), (4, false), (5, true)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, layer_data.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"iovl"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &layer_data,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let mid_cap = zencodec::ResourceLimits::default().with_max_memory(150_000);
    let fit_irot = zencodec::ResourceLimits::default().with_max_memory(240_000);
    let fit_clap = zencodec::ResourceLimits::default().with_max_memory(196_800);

    for (label, bytes, orient, fit_limits) in [
        ("iovl_irot", &avif_irot, OrientationHint::Preserve, fit_irot),
        ("iovl_clap", &avif_clap, OrientationHint::Preserve, fit_clap),
        (
            "iovl_outer_irot_correct",
            &avif_outer_irot,
            OrientationHint::Correct,
            fit_irot,
        ),
    ] {
        let err_buf = AvifDecoderConfig::new()
            .job()
            .with_limits(mid_cap)
            .with_orientation(orient)
            .decoder(Cow::Borrowed(bytes), &[])
            .unwrap()
            .decode()
            .unwrap_err();
        assert_eq!(err_buf.error().category(), expected_cat, "{label} buffered");

        let err_stream = AvifDecoderConfig::new()
            .job()
            .with_limits(mid_cap)
            .with_orientation(orient)
            .streaming_decoder(Cow::Borrowed(bytes), &[])
            .err()
            .unwrap_or_else(|| panic!("{label} streaming must reject under 150KB"));
        assert_eq!(
            err_stream.error().category(),
            expected_cat,
            "{label} stream"
        );

        use zencodec::CodecErrorExt as _;
        let mut shim = ReadAtShim(SpyReadAt::new(bytes.clone()));
        let mut sink = CollectSink::new();
        let err_seek = AvifDecoderConfig::new()
            .job()
            .with_limits(mid_cap)
            .with_orientation(orient)
            .push_decoder_from_source(&mut shim, &mut sink, &[])
            .unwrap_err();
        assert_eq!(
            err_seek.error_category(),
            Some(expected_cat),
            "{label} seek"
        );

        let mut inc = AvifDecoderConfig::new()
            .job()
            .with_limits(mid_cap)
            .with_orientation(orient)
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut src_inc = SpyReadAt::new(bytes.clone());
        let mut sink_inc = CollectSink::new();
        let err_inc = drive_from_read_at(
            &mut *inc,
            &mut src_inc,
            &mut sink_inc,
            None,
            DriveOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err_inc.error_category(), Some(expected_cat), "{label} inc");

        let budget = StorageBudget::new(16 * 1024 * 1024, 1024);
        let ctrl = AvifDecoderConfig::new()
            .job()
            .with_limits(mid_cap)
            .with_orientation(orient)
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
        let mut src_c = SliceReadAt::new(bytes);
        let mut sink_c = CollectSink::new();
        let err_ctrl = drive_from_read_at(
            &mut pdec,
            &mut src_c,
            &mut sink_c,
            None,
            DriveOptions::default(),
        )
        .unwrap_err();
        assert_eq!(
            err_ctrl.error_category(),
            Some(expected_cat),
            "{label} ctrl"
        );
        drop(pdec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);

        // Exact fit succeeds across buffered, seekable, and incremental.
        AvifDecoderConfig::new()
            .job()
            .with_limits(fit_limits)
            .with_orientation(orient)
            .decoder(Cow::Borrowed(bytes), &[])
            .unwrap()
            .decode()
            .unwrap_or_else(|e| panic!("{label} must succeed at exact fit: {e}"));
    }
}

#[test]
fn incremental_grid_batch_reader_validates_inherited_to_end_bounds() {
    // 1x2 grid of small tiles (< 64 KiB total so incremental uses `read_tile_row_batched`),
    // where each tile slices 0..tile_len of an intermediate method-2 item (id 11) that
    // itself requested 0..500_000 of an open-ended File item (id 10) inside mdat!
    let mono = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let mono_p = AvifParser::from_bytes(&mono).unwrap();
    let tile_data = mono_p.primary_data().unwrap().into_owned();
    let av1c = mono_p.av1_config().cloned().unwrap();
    let grid_desc = grid_descriptor(1, 2, 10, 3);

    let bad_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(10, 3),
                    prop_ispe(5, 3),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[
                iref_single(b"dimg", 1, &[2, 3]),
                iref_single(b"iloc", 11, &[10]),
                iref_single(b"iloc", 2, &[11]),
                iref_single(b"iloc", 3, &[11]),
            ]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 10,
                    method: 0,
                    extents: vec![(0, mdat_off, 0)], // open-ended to end of mdat!
                },
                IlocItemSpec {
                    item_id: 11,
                    method: 2,
                    extents: vec![(1, 0, 500_000)], // escapes mdat!
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 2,
                    extents: vec![(1, 0, tile_data.len() as u64)], // child slice fits mdat!
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 2,
                    extents: vec![(1, 0, tile_data.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"grid"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_data,
    );

    // Buffered must reject
    assert!(
        ManagedAvifDecoder::new(&bad_grid, &DecoderConfig::default())
            .and_then(|mut d| d.decode(&Unstoppable))
            .is_err(),
        "buffered decoder must reject grid tile inheriting out-of-bounds to_end_bounds"
    );

    // Seekable must reject
    let mut shim = ReadAtShim(SpyReadAt::new(bad_grid.clone()));
    let mut sink_s = CollectSink::new();
    assert!(
        AvifDecoderConfig::new()
            .job()
            .push_decoder_from_source(&mut shim, &mut sink_s, &[])
            .is_err(),
        "seekable decoder must reject grid tile inheriting out-of-bounds to_end_bounds"
    );

    // Incremental batch reader (`read_tile_row_batched`) MUST reject identically!
    let mut inc = AvifDecoderConfig::new()
        .job()
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_i = SpyReadAt::new(bad_grid.clone());
    let mut sink_i = CollectSink::new();
    assert!(
        drive_from_read_at(
            &mut *inc,
            &mut src_i,
            &mut sink_i,
            None,
            DriveOptions::default(),
        )
        .is_err(),
        "incremental batch grid reader must reject inherited out-of-bounds to_end_anchor_bounds"
    );

    // Controlled must reject and release StorageBudget
    let budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&[], budget.clone())
        .unwrap();
    let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src_c = SliceReadAt::new(&bad_grid);
    let mut sink_c = CollectSink::new();
    assert!(
        drive_from_read_at(
            &mut pdec,
            &mut src_c,
            &mut sink_c,
            None,
            DriveOptions::default(),
        )
        .is_err(),
        "controlled decoder must reject grid tile inheriting out-of-bounds to_end_bounds"
    );
    drop(pdec);
    assert_eq!(budget.reserved_bytes(), 0);
    assert_eq!(budget.reserved_objects(), 0);
}

#[test]
fn controlled_single_pass_obu_pruning_enforces_storage_budget() {
    // 2-layer AVIF with `a1op = 0, lsel = 0` (no `a1lx`), so the entire primary item
    // is read into `StorageBudget` and OBU pruning allocates a second buffer for layer 0.
    // Confirm that pruning charges `StorageBudget` (so a tight budget fails with
    // `Storage(Bytes` instead of bypassing `StorageBudget` via unbudgeted `Vec`).
    // Use `mono_5x3_8b_full.avif` (5x3 -> 45 B output strip) so `write_rows` only needs
    // 45 B in `StorageBudget` while `payload.len() + layer0_len` (~4.2 KiB) dominates!
    let mono = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&mono).unwrap();
    let anim0 = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    // Build payload: layer 0 (SeqHdr + Frame(sid=0)) + padded layer 1 Frame(sid=1, ~4 KiB)
    let mut payload = Vec::new();
    let mut pos = 0usize;
    while pos < anim0.len() {
        let b0 = anim0[pos];
        let obu_type = (b0 >> 3) & 0x0F;
        let has_ext = (b0 & 0x04) != 0;
        let has_size = (b0 & 0x02) != 0;
        let mut cur = pos + 1 + usize::from(has_ext);
        let end = if has_size {
            let mut sz = 0usize;
            for i in 0..8u32 {
                let byte = anim0[cur];
                cur += 1;
                sz |= usize::from(byte & 0x7F) << (i * 7);
                if (byte & 0x80) == 0 {
                    break;
                }
            }
            cur + sz
        } else {
            anim0.len()
        };
        if obu_type == 1 || obu_type == 2 {
            payload.extend_from_slice(&anim0[pos..end]);
        } else if obu_type == 6 {
            let body = &anim0[cur..end];
            payload.push((b0 & !0x04) | 0x06);
            payload.push(0x00); // sid=0
            let mut s = body.len();
            loop {
                let mut byte = (s & 0x7F) as u8;
                s >>= 7;
                if s != 0 {
                    byte |= 0x80;
                }
                payload.push(byte);
                if s == 0 {
                    break;
                }
            }
            payload.extend_from_slice(body);
        }
        pos = end;
    }
    let layer0_len = payload.len();
    // Append a large spatial_id=1 frame OBU (4096 bytes) so pruning is required.
    let sid1_payload_len = 4096usize;
    payload.push(0x36); // obu_type=6, ext=1, size=1
    payload.push(1 << 3); // spatial_id=1
    payload.push((sid1_payload_len & 0x7F) as u8 | 0x80);
    payload.push((sid1_payload_len >> 7) as u8);
    payload.push(0x10); // show_frame=1, keyframe
    payload.resize(payload.len() + sid1_payload_len - 1, 0xAA);

    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(5, 3),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                    prop_a1op(0),
                    prop_lsel(0),
                ],
                &[(
                    1,
                    &[(1, false), (2, true), (3, false), (4, true), (5, true)],
                )],
            );
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 1,
                method: 0,
                extents: vec![(0, mdat_off, payload.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iloc,
                iinf_v0(&[infe_v2(1, b"av01")]),
                props,
            ]
            .concat()
        },
        &payload,
    );

    // Budget can hold baseline + full payload (`payload.len()`), but NOT `payload.len() + layer0_len`!
    // Pin remaining headroom right after AdoptInterpretation-ready (`Final` boundary) so
    // reading `primary_buf` succeeds and allocating the pruned buffer hits `Storage(Bytes)`.
    use zencodec::decode::{BoundaryAction, Event};
    use zencodec_io::{ControlledEvent, ControlledStepper, ReadAtCursor, Yield};

    let total_budget = 512 * 1024usize;
    let budget = StorageBudget::new(total_budget, 256);
    let dec = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&[], budget.clone())
        .unwrap();
    let mut src = SliceReadAt::new(&avif);
    let mut sink = CollectSink::new();
    let mut stepper = ControlledStepper::new(dec, &mut sink);
    let mut cursor = ReadAtCursor::new(DriveOptions::default());

    let boundary = loop {
        match cursor.next(&mut src, &mut stepper, None).unwrap() {
            Yield::Output(ControlledEvent::Suspended(b)) => match b.facts().state {
                zencodec::decode::InterpretationState::Provisional => {
                    stepper
                        .resume(b.id(), BoundaryAction::ContinueReading, None)
                        .unwrap();
                }
                zencodec::decode::InterpretationState::Final => break b,
                other => panic!("unexpected boundary state {other:?}"),
            },
            Yield::Output(ControlledEvent::Decode(_)) => continue,
            other => panic!("unexpected event before Final: {other:?}"),
        }
    };

    let avail = total_budget - budget.reserved_bytes();
    // Leave `payload.len() + layer0_len - 1`: enough for `primary_buf` (`payload.len()`),
    // 1 byte too small for simultaneous `primary_buf + pruned_buf`!
    let _pin = budget
        .bytes(avail - (payload.len() + layer0_len - 1))
        .unwrap();
    stepper
        .resume(boundary.id(), BoundaryAction::AdoptInterpretation, None)
        .unwrap();
    let err = loop {
        match cursor.next(&mut src, &mut stepper, None) {
            Ok(Yield::Output(ControlledEvent::Decode(_))) => continue,
            Ok(Yield::Finished(_)) => {
                panic!(
                    "pruning must charge StorageBudget and fail 1 byte short of payload + pruned"
                )
            }
            Err(e) => break format!("{e:?}"),
            Ok(other) => panic!("unexpected event: {other:?}"),
        }
    };
    assert!(
        err.contains("Storage(Bytes") && err.contains(&format!("requested: {layer0_len}")),
        "expected Storage(Bytes {{ requested: {layer0_len} }}) when pruned OBU buffer exceeds StorageBudget, got: {err}"
    );
    drop(stepper);
    drop(_pin);
    assert_eq!(budget.reserved_bytes(), 0);
    assert_eq!(budget.reserved_objects(), 0);

    // With exact `payload.len() + layer0_len` headroom, controlled decode succeeds!
    let budget_ok = StorageBudget::new(total_budget, 256);
    let dec_ok = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&[], budget_ok.clone())
        .unwrap();
    let mut src_ok = SliceReadAt::new(&avif);
    let mut sink_ok = CollectSink::new();
    let mut stepper_ok = ControlledStepper::new(dec_ok, &mut sink_ok);
    let mut cursor_ok = ReadAtCursor::new(DriveOptions::default());
    let b_ok = loop {
        match cursor_ok.next(&mut src_ok, &mut stepper_ok, None).unwrap() {
            Yield::Output(ControlledEvent::Suspended(b)) => match b.facts().state {
                zencodec::decode::InterpretationState::Provisional => {
                    stepper_ok
                        .resume(b.id(), BoundaryAction::ContinueReading, None)
                        .unwrap();
                }
                zencodec::decode::InterpretationState::Final => break b,
                other => panic!("unexpected boundary state {other:?}"),
            },
            Yield::Output(ControlledEvent::Decode(_)) => continue,
            other => panic!("unexpected event: {other:?}"),
        }
    };
    let avail_ok = total_budget - budget_ok.reserved_bytes();
    let _pin_ok = budget_ok
        .bytes(avail_ok - (payload.len() + layer0_len))
        .unwrap();
    stepper_ok
        .resume(b_ok.id(), BoundaryAction::AdoptInterpretation, None)
        .unwrap();
    loop {
        match cursor_ok.next(&mut src_ok, &mut stepper_ok, None).unwrap() {
            Yield::Output(ControlledEvent::Decode(_)) => continue,
            Yield::Finished(ControlledEvent::Decode(Event::Done(info))) => {
                assert_eq!((info.width, info.height), (5, 3));
                break;
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    drop(stepper_ok);
    drop(_pin_ok);
    assert_eq!(budget_ok.reserved_bytes(), 0);
    assert_eq!(budget_ok.reserved_objects(), 0);
}

#[test]
fn grid_strip_streaming_stays_within_strip_plus_one_tile_budget() {
    // 1x4 grid of 150x150 tiles (`1 tile = 67,500 B`, `1-row strip = 600x150x3 = 270,000 B`).
    // Incremental strip stitching peaks at `strip + 1 tile = 337,500 B` instead of retaining
    // all 4 converted tiles simultaneously (`4 * 67,500 + 270,000 = 540,000 B`).
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let tile_bytes = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    let grid_desc = grid_descriptor(1, 4, 600, 150);
    let avif_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(600, 150),            // 1
                    prop_ispe(150, 150),            // 2
                    prop_av1c(&av1c),               // 3
                    prop_colr_nclx(1, 13, 6, true), // 4
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3, 4, 5])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"grid"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let below_peak = zencodec::ResourceLimits::default().with_max_memory(337_499);
    let exact_peak = zencodec::ResourceLimits::default().with_max_memory(337_500);

    use zencodec::decode::StreamingDecode as _;
    // 1. 1 byte below `strip + 1 tile` must fail across streaming, seekable, incremental, and controlled.
    let mut stream_fail = AvifDecoderConfig::new()
        .job()
        .with_limits(below_peak)
        .streaming_decoder(Cow::Borrowed(&avif_grid), &[])
        .unwrap();
    let err_stream = loop {
        match stream_fail.next_batch() {
            Ok(Some(_)) => continue,
            Ok(None) => panic!("streaming grid must fail 1 byte below strip + 1 tile"),
            Err(e) => break e,
        }
    };
    assert_eq!(err_stream.error().category(), expected_cat);

    use zencodec::CodecErrorExt as _;
    let mut shim_fail = ReadAtShim(SpyReadAt::new(avif_grid.clone()));
    let mut sink_fail = CollectSink::new();
    let err_seek = AvifDecoderConfig::new()
        .job()
        .with_limits(below_peak)
        .push_decoder_from_source(&mut shim_fail, &mut sink_fail, &[])
        .unwrap_err();
    assert_eq!(err_seek.error_category(), Some(expected_cat));

    let mut inc_fail = AvifDecoderConfig::new()
        .job()
        .with_limits(below_peak)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc_fail = SpyReadAt::new(avif_grid.clone());
    let mut sink_inc_fail = CollectSink::new();
    let err_inc = drive_from_read_at(
        &mut *inc_fail,
        &mut src_inc_fail,
        &mut sink_inc_fail,
        None,
        DriveOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err_inc.error_category(), Some(expected_cat));

    let budget_fail = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl_fail = AvifDecoderConfig::new()
        .job()
        .with_limits(below_peak)
        .dyn_controlled_decoder(&[], budget_fail.clone())
        .unwrap();
    let mut pdec_fail = PolicyDecoder::new(ctrl_fail, PolicySet::new());
    let mut src_c_fail = SliceReadAt::new(&avif_grid);
    let mut sink_c_fail = CollectSink::new();
    let err_ctrl = drive_from_read_at(
        &mut pdec_fail,
        &mut src_c_fail,
        &mut sink_c_fail,
        None,
        DriveOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err_ctrl.error_category(), Some(expected_cat));
    drop(pdec_fail);
    assert_eq!(budget_fail.reserved_bytes(), 0);
    assert_eq!(budget_fail.reserved_objects(), 0);

    // 2. Exact `strip + 1 tile` (337,500 B, far below 540,000 B) must succeed across ALL strip paths.
    let mut stream_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_peak)
        .streaming_decoder(Cow::Borrowed(&avif_grid), &[])
        .unwrap();
    let mut stream_rows = Vec::new();
    while let Some((_y, view)) = stream_ok.next_batch().unwrap() {
        for r in 0..view.height() {
            stream_rows.extend_from_slice(view.row(r));
        }
    }
    assert_eq!(stream_rows.len(), 270_000);

    let mut shim_ok = ReadAtShim(SpyReadAt::new(avif_grid.clone()));
    let mut sink_ok = CollectSink::new();
    let seek_info = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_peak)
        .push_decoder_from_source(&mut shim_ok, &mut sink_ok, &[])
        .unwrap();
    assert_eq!((seek_info.width, seek_info.height), (600, 150));
    assert_eq!(sink_ok.bytes(), stream_rows.as_slice());

    let mut inc_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_peak)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc_ok = SpyReadAt::new(avif_grid.clone());
    let mut sink_inc_ok = CollectSink::new();
    drive_from_read_at(
        &mut *inc_ok,
        &mut src_inc_ok,
        &mut sink_inc_ok,
        None,
        DriveOptions::default(),
    )
    .unwrap();
    assert_eq!(sink_inc_ok.bytes(), stream_rows.as_slice());

    let budget_ok = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_peak)
        .dyn_controlled_decoder(&[], budget_ok.clone())
        .unwrap();
    let mut pdec_ok = PolicyDecoder::new(ctrl_ok, PolicySet::new());
    let mut src_c_ok = SliceReadAt::new(&avif_grid);
    let mut sink_c_ok = CollectSink::new();
    drive_from_read_at(
        &mut pdec_ok,
        &mut src_c_ok,
        &mut sink_c_ok,
        None,
        DriveOptions::default(),
    )
    .unwrap();
    assert_eq!(sink_c_ok.bytes(), stream_rows.as_slice());
    drop(pdec_ok);
    assert_eq!(budget_ok.reserved_bytes(), 0);
    assert_eq!(budget_ok.reserved_objects(), 0);
}

#[test]
fn sixteen_bit_iovl_outer_irot_negotiated_rgb8_fits_canvas_plus_rgb8() {
    // 200x200 16-bit `iovl` (`RGB16 = 240,000 B`) with direct outer `irot(90)` under
    // `OrientationHint::Correct`, requested as `RGB8_SRGB` (`120,000 B`).
    // Format negotiation happens BEFORE orientation bake:
    //   peak = max(canvas_16 + rgb8, 2 * rgb8) = 240,000 + 120,000 = 360,000 B
    // (NOT `2 * rgb16 = 480,000 B`).
    use zencodec::decode::StreamingDecode as _;
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let mono_p = AvifParser::from_bytes(&mono10).unwrap();
    let layer_data = mono_p.primary_data().unwrap().into_owned();
    let av1c = mono_p.av1_config().cloned().unwrap();
    let ispe = mono_p.spatial_extents().unwrap();
    let (lw, lh) = (ispe.width, ispe.height);
    assert!(
        u64::from(lw) * u64::from(lh) * 6 + 240_000 <= 360_000,
        "10-bit layer must be small enough that canvas + layer fits 360,000 B"
    );

    let iovl_desc = iovl_descriptor(0, [0, 0, 0, u16::MAX], 200, 200, &[(0, 0)]);
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(200, 200),            // 1
                    prop_ispe(lw, lh),              // 2
                    prop_av1c(&av1c),               // 3
                    prop_colr_nclx(1, 13, 6, true), // 4
                    prop_irot(90),                  // 5
                ],
                &[
                    (1, &[(1, false), (4, false), (5, true)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, layer_data.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"iovl"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &layer_data,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let pref_rgb8 = [PixelFormat::RGB8_SRGB];
    let fit_rgb8 = zencodec::ResourceLimits::default().with_max_memory(360_000);
    let below_rgb8 = zencodec::ResourceLimits::default().with_max_memory(359_999);

    // 1. At `360,000 B` (`canvas_16 + rgb8`, below `2 * rgb16 = 480,000 B`), requesting RGB8
    //    must SUCCEED across all 5 decoder paths!
    let out_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(fit_rgb8)
        .with_orientation(OrientationHint::Correct)
        .decoder(Cow::Borrowed(&avif), &pref_rgb8)
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!(
        out_buf.pixels().format().layout(),
        PixelFormat::RGB8_SRGB.layout()
    );
    assert_eq!((out_buf.info().width, out_buf.info().height), (200, 200));

    let mut stream_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(fit_rgb8)
        .with_orientation(OrientationHint::Correct)
        .streaming_decoder(Cow::Borrowed(&avif), &pref_rgb8)
        .unwrap();
    let mut stream_px = Vec::new();
    while let Some((_y, view)) = stream_ok.next_batch().unwrap() {
        for r in 0..view.height() {
            stream_px.extend_from_slice(view.row(r));
        }
    }
    assert_eq!(stream_px.len(), 120_000);

    use zencodec::CodecErrorExt as _;
    let mut shim_ok = ReadAtShim(SpyReadAt::new(avif.clone()));
    let mut sink_ok = CollectSink::new();
    let seek_info = AvifDecoderConfig::new()
        .job()
        .with_limits(fit_rgb8)
        .with_orientation(OrientationHint::Correct)
        .push_decoder_from_source(&mut shim_ok, &mut sink_ok, &pref_rgb8)
        .unwrap();
    assert_eq!((seek_info.width, seek_info.height), (200, 200));
    assert_eq!(sink_ok.bytes(), stream_px.as_slice());

    let mut inc_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(fit_rgb8)
        .with_orientation(OrientationHint::Correct)
        .dyn_incremental_decoder(&pref_rgb8)
        .unwrap();
    let mut src_inc_ok = SpyReadAt::new(avif.clone());
    let mut sink_inc_ok = CollectSink::new();
    drive_from_read_at(
        &mut *inc_ok,
        &mut src_inc_ok,
        &mut sink_inc_ok,
        None,
        DriveOptions::default(),
    )
    .unwrap();
    assert_eq!(sink_inc_ok.bytes(), stream_px.as_slice());

    let budget_ok = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(fit_rgb8)
        .with_orientation(OrientationHint::Correct)
        .dyn_controlled_decoder(&pref_rgb8, budget_ok.clone())
        .unwrap();
    let mut pdec_ok = PolicyDecoder::new(ctrl_ok, PolicySet::new());
    let mut src_c_ok = SliceReadAt::new(&avif);
    let mut sink_c_ok = CollectSink::new();
    drive_from_read_at(
        &mut pdec_ok,
        &mut src_c_ok,
        &mut sink_c_ok,
        None,
        DriveOptions::default(),
    )
    .unwrap();
    assert_eq!(sink_c_ok.bytes(), stream_px.as_slice());
    drop(pdec_ok);
    assert_eq!(budget_ok.reserved_bytes(), 0);
    assert_eq!(budget_ok.reserved_objects(), 0);

    // 2. 1 byte below `canvas_16 + rgb8` (359,999 B) must reject cleanly across all 5 paths.
    let err_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(below_rgb8)
        .with_orientation(OrientationHint::Correct)
        .decoder(Cow::Borrowed(&avif), &pref_rgb8)
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_buf.error().category(), expected_cat);

    let err_stream = AvifDecoderConfig::new()
        .job()
        .with_limits(below_rgb8)
        .with_orientation(OrientationHint::Correct)
        .streaming_decoder(Cow::Borrowed(&avif), &pref_rgb8)
        .err()
        .expect("streaming must reject 1B below canvas + rgb8");
    assert_eq!(err_stream.error().category(), expected_cat);

    let mut shim_fail = ReadAtShim(SpyReadAt::new(avif.clone()));
    let mut sink_fail = CollectSink::new();
    let err_seek = AvifDecoderConfig::new()
        .job()
        .with_limits(below_rgb8)
        .with_orientation(OrientationHint::Correct)
        .push_decoder_from_source(&mut shim_fail, &mut sink_fail, &pref_rgb8)
        .unwrap_err();
    assert_eq!(err_seek.error_category(), Some(expected_cat));

    let mut inc_fail = AvifDecoderConfig::new()
        .job()
        .with_limits(below_rgb8)
        .with_orientation(OrientationHint::Correct)
        .dyn_incremental_decoder(&pref_rgb8)
        .unwrap();
    let mut src_inc_fail = SpyReadAt::new(avif.clone());
    let mut sink_inc_fail = CollectSink::new();
    let err_inc = drive_from_read_at(
        &mut *inc_fail,
        &mut src_inc_fail,
        &mut sink_inc_fail,
        None,
        DriveOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err_inc.error_category(), Some(expected_cat));

    // 3. With native RGB16 (`preferred = &[]`), 360,000 B is NOT enough for `2 * rgb16 = 480,000 B`,
    //    so orientation bake must reject cleanly across paths.
    let err_native = AvifDecoderConfig::new()
        .job()
        .with_limits(fit_rgb8)
        .with_orientation(OrientationHint::Correct)
        .decoder(Cow::Borrowed(&avif), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_native.error().category(), expected_cat);

    let mut shim_nat = ReadAtShim(SpyReadAt::new(avif.clone()));
    let mut sink_nat = CollectSink::new();
    let err_seek_nat = AvifDecoderConfig::new()
        .job()
        .with_limits(fit_rgb8)
        .with_orientation(OrientationHint::Correct)
        .push_decoder_from_source(&mut shim_nat, &mut sink_nat, &[])
        .unwrap_err();
    assert_eq!(err_seek_nat.error_category(), Some(expected_cat));
}

#[test]
fn a1lx_truncated_to_lower_visible_layer_rejected_across_backends() {
    let k03 = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    let k23 = std::fs::read("tests/vectors/libavif/kodim23_yuv420_8bpc.avif").unwrap();
    let p0 = AvifParser::from_bytes(&k03).unwrap();
    let p1 = AvifParser::from_bytes(&k23).unwrap();
    let obu0 = p0.primary_data().unwrap();
    let obu1 = p1.primary_data().unwrap();
    let av1c = p0.av1_config().cloned().unwrap();

    fn tag_obus_spatial(data: &[u8], spatial_id: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + 8);
        let mut pos = 0usize;
        while pos < data.len() {
            let b0 = data[pos];
            let obu_type = (b0 >> 3) & 0x0F;
            let has_ext = (b0 & 0x04) != 0;
            let has_size = (b0 & 0x02) != 0;
            let mut cur = pos + 1 + usize::from(has_ext);
            let end = if has_size {
                let mut sz = 0usize;
                for i in 0..8u32 {
                    let byte = data[cur];
                    cur += 1;
                    sz |= usize::from(byte & 0x7F) << (i * 7);
                    if (byte & 0x80) == 0 {
                        break;
                    }
                }
                cur + sz
            } else {
                data.len()
            };
            if matches!(obu_type, 1 | 2) {
                if spatial_id == 0 {
                    out.extend_from_slice(&data[pos..end]);
                }
            } else {
                out.push((b0 & !0x04) | 0x06); // ext=1, size=1
                out.push((spatial_id & 3) << 3);
                let payload = &data[cur..end];
                let mut s = payload.len();
                loop {
                    let mut byte = (s & 0x7F) as u8;
                    s >>= 7;
                    if s != 0 {
                        byte |= 0x80;
                    }
                    out.push(byte);
                    if s == 0 {
                        break;
                    }
                }
                out.extend_from_slice(payload);
            }
            pos = end;
        }
        out
    }

    let mut combined = tag_obus_spatial(&obu0, 0);
    let layer0_len = combined.len() as u32;
    combined.extend_from_slice(&tag_obus_spatial(&obu1, 1));

    // `lsel = 1`, while `a1lx` caps layers 0+1 at `layer0_len` so only layer 0 survives the slice.
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(768, 512),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                    prop_a1op(0),
                    prop_lsel(1),
                    prop_a1lx([layer0_len - 4, 4, 0], true),
                ],
                &[(
                    1,
                    &[
                        (1, false),
                        (2, true),
                        (3, false),
                        (4, true),
                        (5, true),
                        (6, false),
                    ],
                )],
            );
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 1,
                method: 0,
                extents: vec![(0, mdat_off, combined.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iloc,
                iinf_v0(&[infe_v2(1, b"av01")]),
                props,
            ]
            .concat()
        },
        &combined,
    );

    let err_rav1d = ManagedAvifDecoder::new(
        &avif,
        &DecoderConfig::new().decode_backend(DecodeBackend::Rav1dSafe),
    )
    .unwrap()
    .decode(&Unstoppable)
    .unwrap_err();
    assert!(
        matches!(err_rav1d.error(), zenavif::Error::Decode { .. }),
        "Rav1dSafe must reject truncated a1lx leaving only lower layer, got {:?}",
        err_rav1d.error()
    );

    #[cfg(feature = "zenav1-aom")]
    {
        let err_aom = ManagedAvifDecoder::new(
            &avif,
            &DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom),
        )
        .unwrap()
        .decode(&Unstoppable)
        .unwrap_err();
        assert!(
            matches!(err_aom.error(), zenavif::Error::Decode { .. }),
            "Zenav1Aom must reject truncated a1lx leaving only lower layer, got {:?}",
            err_aom.error()
        );
    }
}

#[test]
fn push_decoder_grid_enforces_strip_plus_one_tile_budget() {
    // 1x4 grid of 150x150 tiles (`1 tile = 67,500 B`, `row strip = 270,000 B`).
    // `push_decoder` (`decode_to_sink`) decodes & blits 1 tile at a time directly into
    // the sink row buffer: peak = `strip + 1 tile = 337,500 B` (vs `540,000 B` retaining all 4).
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let tile_bytes = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    let grid_desc = grid_descriptor(1, 4, 600, 150);
    let avif_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(600, 150),            // 1
                    prop_ispe(150, 150),            // 2
                    prop_av1c(&av1c),               // 3
                    prop_colr_nclx(1, 13, 6, true), // 4
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3, 4, 5])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"grid"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let below_peak = zencodec::ResourceLimits::default().with_max_memory(337_499);
    let exact_peak = zencodec::ResourceLimits::default().with_max_memory(337_500);

    let mut sink_fail = CollectSink::new();
    let err = AvifDecoderConfig::new()
        .job()
        .with_limits(below_peak)
        .push_decoder(Cow::Borrowed(&avif_grid), &mut sink_fail, &[])
        .unwrap_err();
    assert_eq!(err.error().category(), expected_cat);

    let mut sink_ok = CollectSink::new();
    let info_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_peak)
        .push_decoder(Cow::Borrowed(&avif_grid), &mut sink_ok, &[])
        .expect("push_decoder grid must succeed at strip + 1 tile (337,500 B)");
    assert_eq!((info_ok.width, info_ok.height), (600, 150));
    assert_eq!(sink_ok.bytes().len(), 270_000);
}

#[test]
fn multi_row_streaming_grid_drops_previous_strip_before_next_row() {
    // 2x2 grid of 150x150 tiles (`1 tile = 67,500 B`, `row strip = 300x150x3 = 135,000 B`).
    // Row 0 peak = `strip + 1 tile = 202,500 B`, while `2 * strip = 270,000 B`.
    // Dropping row 0's `strip_buffer`/`output_buffer` before decoding row 1 ensures row 1
    // succeeds under `202,500 B` (and under `315,000 B` when reducing `RGB8 -> RGBA8`).
    use zencodec::decode::StreamingDecode as _;
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let tile_bytes = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    let grid_desc = grid_descriptor(2, 2, 300, 300);
    let avif_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(300, 300),            // 1
                    prop_ispe(150, 150),            // 2
                    prop_av1c(&av1c),               // 3
                    prop_colr_nclx(1, 13, 6, true), // 4
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3, 4, 5])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"grid"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    // 1. Native strips (`270,000 B`, below `2 * strip + 1 tile = 337,500 B`): must emit all 2 rows (300x300).
    let tight_native = zencodec::ResourceLimits::default().with_max_memory(270_000);
    let mut dec = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_native)
        .streaming_decoder(Cow::Borrowed(&avif_grid), &[])
        .unwrap();
    let mut total_bytes = 0usize;
    let mut batches = 0usize;
    while let Some((_y, view)) = dec.next_batch().unwrap() {
        batches += 1;
        total_bytes += view.height() as usize * view.width() as usize * 3;
    }
    assert_eq!(batches, 2);
    assert_eq!(total_bytes, 300 * 300 * 3);

    // 2. Reduced strips (`RGB8 -> RGBA8` = `135,000 + 180,000 = 315,000 B` < `2 * 180,000 = 360,000 B`):
    //    must drop row 0's `output_buffer` before row 1 so both rows succeed!
    let tight_rgba = zencodec::ResourceLimits::default().with_max_memory(315_000);
    let mut dec_rgba = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_rgba)
        .streaming_decoder(Cow::Borrowed(&avif_grid), &[PixelFormat::RGBA8_SRGB])
        .unwrap();
    let mut rgba_bytes = 0usize;
    let mut rgba_batches = 0usize;
    while let Some((_y, view)) = dec_rgba.next_batch().unwrap() {
        rgba_batches += 1;
        rgba_bytes += view.height() as usize * view.width() as usize * 4;
    }
    assert_eq!(rgba_batches, 2);
    assert_eq!(rgba_bytes, 300 * 300 * 4);
}

#[test]
fn ten_bit_mono_grid_rgb16_to_gray8_accounts_for_gray16_intermediate() {
    // 2x2 grid of 10-bit monochrome `mono_gradient_10b_full.avif`:
    // - Grid decode stitches RGB16 (`6 * px` + 1 tile `1.5 * px` = `7.5 * px`).
    // - Negotiating `RGB16 -> GRAY8` runs `collapse_neutral_rgb` (allocating `GRAY16` `2 * px`
    //   while `RGB16` `6 * px` is live -> `8 * px` peak), then downscales `GRAY16 -> GRAY8`.
    // `max_memory_bytes = 8 * px - 1` fits both grid stitch (`7.5 * px`) and `RGB16 + GRAY8` (`7 * px`),
    // so it MUST fail preflight for the `GRAY16` intermediate before allocating `GRAY16`,
    // while `8 * px` MUST succeed!
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let mono_p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = mono_p.primary_data().unwrap().into_owned();
    let av1c = mono_p.av1_config().cloned().unwrap();
    let ispe = mono_p.spatial_extents().unwrap();
    let (tw, th) = (ispe.width, ispe.height);
    let (w, h) = (tw * 2, th * 2);
    let grid_desc = grid_descriptor(2, 2, w as u16, h as u16);

    let avif_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),                // 1
                    prop_ispe(tw, th),              // 2
                    prop_av1c(&av1c),               // 3
                    prop_colr_nclx(1, 13, 6, true), // 4
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3, 4, 5])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"grid"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let px = u64::from(w) * u64::from(h);
    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let below_gray16 = zencodec::ResourceLimits::default().with_max_memory(8 * px - 1);
    let exact_gray16 = zencodec::ResourceLimits::default().with_max_memory(8 * px);
    let pref_gray8 = [PixelFormat::GRAY8_SRGB];

    let err_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(below_gray16)
        .decoder(Cow::Borrowed(&avif_grid), &pref_gray8)
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err_buf.error().category(), expected_cat);

    let ok_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_gray16)
        .decoder(Cow::Borrowed(&avif_grid), &pref_gray8)
        .unwrap()
        .decode()
        .expect("8 * px must succeed for RGB16 -> Gray16 -> Gray8");
    assert_eq!(
        ok_buf.pixels().format().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );
    assert_eq!((ok_buf.info().width, ok_buf.info().height), (w, h));
}

#[test]
fn streaming_decoder_10bit_grid_honors_prefer_8bit() {
    use zencodec::decode::StreamingDecode as _;
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let mono_p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = mono_p.primary_data().unwrap().into_owned();
    let av1c = mono_p.av1_config().cloned().unwrap();
    let ispe = mono_p.spatial_extents().unwrap();
    let (tw, th) = (ispe.width, ispe.height);
    let (w, h) = (tw * 2, th * 2);
    let grid_desc = grid_descriptor(2, 2, w as u16, h as u16);

    let avif_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),                // 1
                    prop_ispe(tw, th),              // 2
                    prop_av1c(&av1c),               // 3
                    prop_colr_nclx(1, 13, 6, true), // 4
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3, 4, 5])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"grid"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let mut cfg = AvifDecoderConfig::new();
    *cfg.inner_mut() = cfg.inner().clone().prefer_8bit(true);

    let full = cfg
        .clone()
        .job()
        .decoder(Cow::Borrowed(&avif_grid), &[])
        .unwrap()
        .decode()
        .expect("whole-image prefer_8bit 10-bit grid decode");
    assert_eq!(
        full.pixels().format().layout(),
        zenpixels::SampleLayout::RGB8
    );

    let mut stream = cfg
        .clone()
        .job()
        .streaming_decoder(Cow::Borrowed(&avif_grid), &[])
        .expect("streaming prefer_8bit 10-bit grid open");
    let mut streamed_bytes = Vec::new();
    while let Some((_y, strip)) = stream
        .next_batch()
        .expect("streaming 10-bit prefer_8bit strip")
    {
        assert_eq!(strip.format().layout(), zenpixels::SampleLayout::RGB8);
        let row_bytes = strip.width() as usize * 3;
        for row in 0..strip.height() {
            streamed_bytes.extend_from_slice(&strip.row(row)[..row_bytes]);
        }
    }
    let full_view = full.pixels();
    let mut expected_bytes = Vec::new();
    let row_bytes = w as usize * 3;
    for row in 0..h {
        expected_bytes.extend_from_slice(&full_view.row(row)[..row_bytes]);
    }
    assert_eq!(streamed_bytes, expected_bytes);

    // Also confirm negotiated RGBA8 output works cleanly with prefer_8bit on 10-bit grid.
    let mut stream_rgba = cfg
        .job()
        .streaming_decoder(Cow::Borrowed(&avif_grid), &[PixelFormat::RGBA8_SRGB])
        .expect("streaming prefer_8bit 10-bit grid -> RGBA8");
    let mut rows = 0u32;
    while let Some((_y, strip)) = stream_rgba.next_batch().expect("RGBA8 strip") {
        assert_eq!(strip.format().layout(), zenpixels::SampleLayout::RGBA8);
        rows += strip.height();
    }
    assert_eq!(rows, h);
}

#[test]
fn push_decoder_multi_row_grid_flushes_row_before_next_row() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zencodec::decode::{
        BatchMeta, DecodeRowSink, RowMetadata, RowStrip, SinkError, StripDimensions,
    };

    struct FlushTrackSink {
        inner: CollectSink,
        delivered_batches: Arc<AtomicUsize>,
    }

    impl DecodeRowSink for FlushTrackSink {
        fn begin(&mut self, width: u32, height: u32, format: PixelFormat) -> Result<(), SinkError> {
            self.inner.begin(width, height, format)
        }

        fn provide_next_buffer(
            &mut self,
            strip: RowStrip,
            format: &PixelFormat,
        ) -> Result<zenpixels::PixelViewMut<'_>, SinkError> {
            self.inner.provide_next_buffer(strip, format)
        }

        fn provide_buffer_with_metadata(
            &mut self,
            meta: BatchMeta,
            dimensions: StripDimensions,
            format: &PixelFormat,
            row_meta: &RowMetadata,
        ) -> Result<zenpixels::PixelViewMut<'_>, SinkError> {
            self.delivered_batches.fetch_add(1, Ordering::SeqCst);
            self.inner
                .provide_buffer_with_metadata(meta, dimensions, format, row_meta)
        }

        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
    }

    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let tile_bytes = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    // Part A: 2x4 8-bit grid (`600x300`, `1 tile = 67,500 B`, `RGB8 strip = 270,000 B`,
    // `RGBA8 strip = 360,000 B`). `flush_pending` peak = 630,000 B (vs 697,500 B if
    // row 1's tile 0 overlapped with `flush_pending`).
    let grid_desc_2x4 = grid_descriptor(2, 4, 600, 300);
    let avif_2x4 = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc_2x4);
            let props = iprp_box(
                &[
                    prop_ispe(600, 300),
                    prop_ispe(150, 150),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                    (6, &[(2, false), (3, true), (4, false)]),
                    (7, &[(2, false), (3, true), (4, false)]),
                    (8, &[(2, false), (3, true), (4, false)]),
                    (9, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3, 4, 5, 6, 7, 8, 9])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc_2x4.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 6,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 7,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 8,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 9,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"grid"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                    infe_v2(6, b"av01"),
                    infe_v2(7, b"av01"),
                    infe_v2(8, b"av01"),
                    infe_v2(9, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let mut sink_fail = CollectSink::new();
    let err = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(629_999))
        .push_decoder(
            Cow::Borrowed(&avif_2x4),
            &mut sink_fail,
            &[PixelFormat::RGBA8_SRGB],
        )
        .unwrap_err();
    assert_eq!(err.error().category(), expected_cat);

    let delivered = Arc::new(AtomicUsize::new(0));
    let mut sink_ok = FlushTrackSink {
        inner: CollectSink::new(),
        delivered_batches: delivered.clone(),
    };
    let info = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(630_000))
        .push_decoder(
            Cow::Borrowed(&avif_2x4),
            &mut sink_ok,
            &[PixelFormat::RGBA8_SRGB],
        )
        .expect("push_decoder multi-row grid must fit 630,000 B");
    assert_eq!((info.width, info.height), (600, 300));
    assert_eq!(delivered.load(Ordering::SeqCst), 2);
    assert_eq!(sink_ok.inner.bytes().len(), 600 * 300 * 4);

    // Part B: 2x1 grid with valid tile 0 (row 0) and corrupt tile 1 (row 1).
    // Row 0 MUST flush its converted strip to the inner sink BEFORE row 1 fails.
    let grid_desc_2x1 = grid_descriptor(2, 1, 150, 300);
    let mut mdat_payload = tile_bytes.clone();
    let bad_offset_rel = mdat_payload.len() as u64;
    mdat_payload.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let avif_2x1_bad_row1 = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc_2x1);
            let props = iprp_box(
                &[
                    prop_ispe(150, 300),
                    prop_ispe(150, 150),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc_2x1.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off + bad_offset_rel, 4)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"grid"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &mdat_payload,
    );

    let delivered_before_err = Arc::new(AtomicUsize::new(0));
    let mut sink_partial = FlushTrackSink {
        inner: CollectSink::new(),
        delivered_batches: delivered_before_err.clone(),
    };
    let _err_row1 = AvifDecoderConfig::new()
        .job()
        .push_decoder(
            Cow::Borrowed(&avif_2x1_bad_row1),
            &mut sink_partial,
            &[PixelFormat::RGBA8_SRGB],
        )
        .unwrap_err();
    assert_eq!(
        delivered_before_err.load(Ordering::SeqCst),
        1,
        "row 0 must be converted and flushed to inner sink BEFORE row 1 decodes"
    );
}

#[test]
fn non_grid_push_decoder_accounts_for_live_strip_and_drops_before_flush() {
    // 64x64 non-grid 12-bit image reduced to `RGB8`:
    //   `strip_h = 64` (whole image in one strip), `RGB16` strip = 24,576 B, `RGB8` dst = 12,288 B.
    //   Phase 1 (`strip_pixels + NegotiatingSink::scratch`) = 49,152 B.
    //   Phase 2 (`scratch + converted`, with `strip_pixels` dropped) = 36,864 B (vs 61,440 B 3-buffer).
    let anim =
        std::fs::read("zenavif-parse/tests/colors-animated-12bpc-keyframes-0-2-3.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let frame0 = anim_p.frame(0).unwrap().data.into_owned();
    let av1_meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(&frame0).unwrap();
    let av1c = zenavif_parse::AV1Config {
        profile: av1_meta.seq_profile,
        level: 0,
        tier: 0,
        bit_depth: av1_meta.bit_depth,
        monochrome: av1_meta.monochrome,
        chroma_subsampling_x: 1,
        chroma_subsampling_y: 1,
        chroma_sample_position: 0,
    };
    let single_12bit = assemble_avif_with_mdat(
        |mdat_off| {
            let props = iprp_box(
                &[
                    prop_ispe(64, 64),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[(1, &[(1, false), (2, true), (3, false)])],
            );
            let iloc = iloc_v1_u32(&[IlocItemSpec {
                item_id: 1,
                method: 0,
                extents: vec![(0, mdat_off, frame0.len() as u64)],
            }]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"av01")]),
                iloc,
                props,
            ]
            .concat()
        },
        &frame0,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));

    // 49,151 B passes initial `check_streaming_decode_limits` (24,576 B) but MUST reject
    // during `NegotiatingSink` staging because `strip_pixels + scratch = 49,152 B` are live.
    let mut sink_below = CollectSink::new();
    let err = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(49_151))
        .push_decoder(
            Cow::Borrowed(&single_12bit),
            &mut sink_below,
            &[PixelFormat::RGB8_SRGB],
        )
        .unwrap_err();
    assert_eq!(err.error().category(), expected_cat);

    // 49,152 B MUST succeed (whereas a 3-buffer overlap would need 61,440 B).
    let mut sink_exact = CollectSink::new();
    let info = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(49_152))
        .push_decoder(
            Cow::Borrowed(&single_12bit),
            &mut sink_exact,
            &[PixelFormat::RGB8_SRGB],
        )
        .expect("49,152 B fits 2-buffer peak cleanly");
    assert_eq!((info.width, info.height), (64, 64));
    assert_eq!(sink_exact.bytes().len(), 64 * 64 * 3);

    // Multi-strip 150x150 `RGB8 -> RGBA8` (`strip_h = 64`):
    // Phase 1 = 57,600 B, Phase 2 = 67,200 B (3-buffer = 96,000 B).
    // At 67,500 B (`w * h * 3`), push_decoder must succeed across all 3 strips.
    let anim8 = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let mut sink_8 = CollectSink::new();
    let info8 = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(67_500))
        .push_decoder(
            Cow::Borrowed(&anim8),
            &mut sink_8,
            &[PixelFormat::RGBA8_SRGB],
        )
        .expect("multi-strip non-grid push_decoder must succeed at 67,500 B (< 96,000 B)");
    assert_eq!((info8.width, info8.height), (150, 150));
    assert_eq!(sink_8.bytes().len(), 150 * 150 * 4);
}

#[test]
fn streaming_decoder_10bit_prefer_8bit_grid_passes_rgb8_budget() {
    use zencodec::decode::StreamingDecode as _;
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let mono_p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = mono_p.primary_data().unwrap().into_owned();
    let av1c = mono_p.av1_config().cloned().unwrap();
    let ispe = mono_p.spatial_extents().unwrap();
    let (tw, th) = (ispe.width, ispe.height);
    // 3x2 grid: `6` tiles, `row strip = 2 * tile_px * 3 = 6 * tile_px`.
    // Col 1 conversion peak (`strip RGB8 + tile16 + tile8`) = `(6 + 9) * tile_px = 15 * tile_px`.
    // Full RGB8 = `18 * tile_px`; Full RGB16 = `36 * tile_px`.
    let (w, h) = (tw * 2, th * 3);
    let grid_desc = grid_descriptor(3, 2, w as u16, h as u16);

    let avif_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),
                    prop_ispe(tw, th),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                    (6, &[(2, false), (3, true), (4, false)]),
                    (7, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3, 4, 5, 6, 7])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 6,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 7,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"grid"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                    infe_v2(6, b"av01"),
                    infe_v2(7, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let px = u64::from(w) * u64::from(h);
    let rgb8_budget = px * 3; // 18 * tile_px (rejects RGB16 = 36 * tile_px)
    let tight_tile_budget = u64::from(tw) * u64::from(th) * 15; // strip RGB8 + col 1 conv peak

    let mut cfg8 = AvifDecoderConfig::new();
    *cfg8.inner_mut() = cfg8.inner().clone().prefer_8bit(true);

    // 1. RGB8-sized budget (`3 * px`, rejects RGB16) must succeed for streaming 10-bit `prefer_8bit`.
    let mut stream8 = cfg8
        .clone()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(rgb8_budget))
        .streaming_decoder(Cow::Borrowed(&avif_grid), &[])
        .expect("10-bit prefer_8bit streaming grid must pass initial RGB8-sized limit");
    let mut total_rows = 0u32;
    while let Some((_y, strip)) = stream8.next_batch().expect("RGB8 strip") {
        assert_eq!(strip.format().layout(), zenpixels::SampleLayout::RGB8);
        total_rows += strip.height();
    }
    assert_eq!(total_rows, h);

    // 2. Tight `strip + col1 conv` budget (`15 * tile_px`, strictly below `3 * px`) also succeeds
    //    across streaming, push_decoder, seekable, incremental, and controlled paths.
    let mut stream_tight = cfg8
        .clone()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(tight_tile_budget))
        .streaming_decoder(Cow::Borrowed(&avif_grid), &[])
        .expect("3x2 10-bit prefer_8bit streaming grid fits strip + col1 conv");
    let mut tight_rows = 0u32;
    while let Some((_y, strip)) = stream_tight.next_batch().expect("tight RGB8 strip") {
        tight_rows += strip.height();
    }
    assert_eq!(tight_rows, h);

    let mut sink_push = CollectSink::new();
    let push_info = cfg8
        .clone()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(tight_tile_budget))
        .push_decoder(Cow::Borrowed(&avif_grid), &mut sink_push, &[])
        .expect("push_decoder 3x2 10-bit prefer_8bit grid fits 15 * tile_px");
    assert_eq!((push_info.width, push_info.height), (w, h));
    assert_eq!(sink_push.bytes().len(), (px * 3) as usize);

    let mut shim_seek = ReadAtShim(SpyReadAt::new(avif_grid.clone()));
    let mut sink_seek = CollectSink::new();
    let seek_info = cfg8
        .clone()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(tight_tile_budget))
        .push_decoder_from_source(&mut shim_seek, &mut sink_seek, &[])
        .expect("seekable 3x2 10-bit prefer_8bit grid fits 15 * tile_px");
    assert_eq!((seek_info.width, seek_info.height), (w, h));
    assert_eq!(sink_seek.bytes().len(), (px * 3) as usize);

    let mut inc = cfg8
        .clone()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(tight_tile_budget))
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif_grid.clone());
    let mut sink_inc = CollectSink::new();
    let (inc_info, _) = drive_from_read_at(
        &mut *inc,
        &mut src_inc,
        &mut sink_inc,
        None,
        DriveOptions::default(),
    )
    .expect("incremental 3x2 10-bit prefer_8bit grid fits 15 * tile_px");
    assert_eq!((inc_info.width, inc_info.height), (w, h));

    let ctrl_budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = cfg8
        .clone()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(tight_tile_budget))
        .dyn_controlled_decoder(&[], ctrl_budget.clone())
        .unwrap();
    let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src_ctrl = SliceReadAt::new(&avif_grid);
    let mut sink_ctrl = CollectSink::new();
    let (ctrl_info, _) = drive_from_read_at(
        &mut pdec,
        &mut src_ctrl,
        &mut sink_ctrl,
        None,
        DriveOptions::default(),
    )
    .expect("controlled 3x2 10-bit prefer_8bit grid fits 15 * tile_px");
    assert_eq!((ctrl_info.width, ctrl_info.height), (w, h));
    drop(pdec);
    assert_eq!(ctrl_budget.reserved_bytes(), 0);
    assert_eq!(ctrl_budget.reserved_objects(), 0);

    // 3. Whole-image `prefer_8bit=false` rejects `rgb8_budget`, and streaming `prefer_8bit=false`
    //    rejects below its `RGB16` strip + tile peak (`18 * tile_px`).
    let mut cfg16 = AvifDecoderConfig::new();
    *cfg16.inner_mut() = cfg16.inner().clone().prefer_8bit(false);
    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let err16_full = cfg16
        .clone()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(rgb8_budget))
        .decoder(Cow::Borrowed(&avif_grid), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(err16_full.error().category(), expected_cat);

    let mut stream16 = cfg16
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(rgb8_budget - 1))
        .streaming_decoder(Cow::Borrowed(&avif_grid), &[])
        .expect("3x2 RGB16 single row strip (12 * tile_px) opens, then next_batch rejects at 18 * tile_px");
    let err16_stream = stream16.next_batch().unwrap_err();
    assert_eq!(err16_stream.error().category(), expected_cat);
}

#[test]
fn non_neutral_16bit_iovl_with_gray8_rgb8_fallback_enforces_9bpp_peak() {
    // 128x128 12-bit `iovl` (monochrome metadata on item 1, colored 64x64 layer at (0,0)).
    // Compositing peak = canvas (98,304 B) + layer (24,576 B) = 122,880 B = 7.5 * px.
    // Requested `[GRAY8, RGB8]` with `source_is_gray = true` declines `GRAY8` on non-neutral
    // pixels and falls through to `RGB8`: `RGB16` (6 B/px) + `RGB8` (3 B/px) = 9 * px = 147,456 B!
    let anim =
        std::fs::read("zenavif-parse/tests/colors-animated-12bpc-keyframes-0-2-3.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let frame0 = anim_p.frame(0).unwrap().data.into_owned();
    let av1_meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(&frame0).unwrap();
    let color_av1c = zenavif_parse::AV1Config {
        profile: av1_meta.seq_profile,
        level: 0,
        tier: 0,
        bit_depth: av1_meta.bit_depth,
        monochrome: false,
        chroma_subsampling_x: 1,
        chroma_subsampling_y: 1,
        chroma_sample_position: 0,
    };
    let mono_av1c = zenavif_parse::AV1Config {
        monochrome: true,
        chroma_subsampling_x: 1,
        chroma_subsampling_y: 1,
        ..color_av1c.clone()
    };

    let (w, h) = (128u32, 128u32);
    let iovl_desc = iovl_descriptor(0, [0, 0, 0, u16::MAX], w, h, &[(0, 0)]);
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),                // 1
                    prop_ispe(64, 64),              // 2
                    prop_av1c(&mono_av1c),          // 3 (sets probe monochrome = true)
                    prop_av1c(&color_av1c),         // 4
                    prop_colr_nclx(1, 13, 6, true), // 5
                ],
                &[
                    (1, &[(1, false), (3, false), (5, false)]),
                    (2, &[(2, false), (4, true), (5, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, frame0.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"iovl"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &frame0,
    );

    let px = u64::from(w) * u64::from(h);
    let pref = [PixelFormat::GRAY8_SRGB, PixelFormat::RGB8_SRGB];
    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));

    // At 8 * px (131,072 B, which only covers Gray16 path) -> MUST reject preflight!
    for limit in [8 * px, 9 * px - 1] {
        let err_buf = AvifDecoderConfig::new()
            .job()
            .with_limits(zencodec::ResourceLimits::default().with_max_memory(limit))
            .decoder(Cow::Borrowed(&avif), &pref)
            .unwrap()
            .decode()
            .unwrap_err();
        assert_eq!(err_buf.error().category(), expected_cat);

        let err_stream = AvifDecoderConfig::new()
            .job()
            .with_limits(zencodec::ResourceLimits::default().with_max_memory(limit))
            .streaming_decoder(Cow::Borrowed(&avif), &pref)
            .err()
            .expect("streaming iovl must enforce 9 B/px peak at preflight");
        assert_eq!(err_stream.error().category(), expected_cat);

        let ctrl = AvifDecoderConfig::new()
            .job()
            .with_limits(zencodec::ResourceLimits::default().with_max_memory(limit))
            .dyn_controlled_decoder(&pref, StorageBudget::new(64 * 1024 * 1024, 4096))
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(ctrl, PolicySet::new());
        let mut src = SliceReadAt::new(&avif);
        let mut sink_ctrl = CollectSink::new();
        let err_ctrl = drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink_ctrl,
            None,
            DriveOptions::default(),
        )
        .unwrap_err();
        assert!(
            format!("{err_ctrl:?}").contains("ResourceLimit")
                || format!("{err_ctrl:?}").contains("Limit")
        );
    }

    // At 9 * px (147,456 B) -> MUST succeed and fall through to RGB8!
    let ok_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(9 * px))
        .decoder(Cow::Borrowed(&avif), &pref)
        .unwrap()
        .decode()
        .expect("9 * px must fit RGB16 -> RGB8 fallback peak");
    assert_eq!(
        ok_buf.pixels().format().layout(),
        PixelFormat::RGB8_SRGB.layout()
    );
    assert_eq!((ok_buf.info().width, ok_buf.info().height), (w, h));
}

#[test]
fn iden_wrapped_grid_push_decoder_accounts_for_retained_raster_and_strips() {
    // 2x2 grid (`300x300` RGB8 = 270,000 B) wrapped in `iden` with `pre_transforms = [irot(0)]`.
    // `is_grid()` is true, yet `decode_to_sink_with_frame_info` falls through to
    // `StripConverter::new_from_pixels`, keeping the 270,000 B raster live while converting
    // `RGB8 -> RGBA8` strips (`strip_h = 64`: RGB8 strip = 57,600 B, RGBA8 = 76,800 B).
    // Flush peak = `270,000 + 57,600 + 76,800 = 404,400 B` (vs 337,500 B if retained raster ignored).
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let tile_bytes = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    let grid_desc = grid_descriptor(2, 2, 300, 300);
    let avif_iden_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(300, 300),
                    prop_ispe(150, 150),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                    prop_irot(0),
                ],
                &[
                    (1, &[(1, false), (4, false), (5, true)]),
                    (2, &[(1, false), (4, false), (5, true)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                    (6, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[
                iref_single(b"dimg", 1, &[2]),
                iref_single(b"dimg", 2, &[3, 4, 5, 6]),
            ]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 2,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 6,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iden"),
                    infe_v2(2, b"grid"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                    infe_v2(6, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let mut sink_below = CollectSink::new();
    let err = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(404_399))
        .push_decoder(
            Cow::Borrowed(&avif_iden_grid),
            &mut sink_below,
            &[PixelFormat::RGBA8_SRGB],
        )
        .unwrap_err();
    assert_eq!(err.error().category(), expected_cat);

    let mut sink_ok = CollectSink::new();
    let info = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(404_400))
        .push_decoder(
            Cow::Borrowed(&avif_iden_grid),
            &mut sink_ok,
            &[PixelFormat::RGBA8_SRGB],
        )
        .expect(
            "404,400 B fits retained raster (270,000) + RGB8 strip (57,600) + RGBA8 strip (76,800)",
        );
    assert_eq!((info.width, info.height), (300, 300));
    assert_eq!(sink_ok.bytes().len(), 300 * 300 * 4);
}

#[test]
fn neutral_rgb16_with_gray8_rgb8_fallback_succeeds_at_8bpp() {
    // 2x2 10-bit monochrome grid wrapped in `iden` (`irot(0)`) produces a neutral `RGB16`
    // raster (`6 B/px` = `147,456 B`, since grids disable `native_gray`), with stitch peak
    // `7.5 * px` (`184,320 B`). Requested as `[GRAY8, RGB8]`:
    // because the `RGB16` raster IS neutral, `collapse_neutral_rgb` succeeds at `8 * px`
    // (`196,608 B`), so adding `RGB8` as fallback MUST NOT inflate preflight to `9 * px`.
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = p.primary_data().unwrap().into_owned();
    let av1c = p.av1_config().cloned().unwrap();
    let ispe = p.spatial_extents().unwrap();
    let (tw, th) = (ispe.width, ispe.height);
    let (w, h) = (tw * 2, th * 2);
    let grid_desc = grid_descriptor(2, 2, w as u16, h as u16);

    let avif_neutral_grid = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),
                    prop_ispe(tw, th),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                    prop_irot(0),
                ],
                &[
                    (1, &[(1, false), (4, false), (5, true)]),
                    (2, &[(1, false), (4, false), (5, true)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                    (6, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[
                iref_single(b"dimg", 1, &[2]),
                iref_single(b"dimg", 2, &[3, 4, 5, 6]),
            ]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 2,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 6,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iden"),
                    infe_v2(2, b"grid"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                    infe_v2(6, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let px = u64::from(w) * u64::from(h);
    let pref = [PixelFormat::GRAY8_SRGB, PixelFormat::RGB8_SRGB];
    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));

    // At 8 * px - 1 -> MUST fail (`Gray16` intermediate needs `8 * px`).
    let below_err = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px - 1))
        .decoder(Cow::Borrowed(&avif_neutral_grid), &pref)
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(below_err.error().category(), expected_cat);

    // At exact 8 * px -> MUST succeed and output GRAY8 across buffered, seekable, incremental, controlled!
    let ok_buf = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px))
        .decoder(Cow::Borrowed(&avif_neutral_grid), &pref)
        .unwrap()
        .decode()
        .expect("neutral RGB16 + [Gray8, RGB8] must succeed at 8 B/px");
    assert_eq!(
        ok_buf.pixels().format().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );

    let mut shim_seek = ReadAtShim(SpyReadAt::new(avif_neutral_grid.clone()));
    let mut sink_seek = CollectSink::new();
    let seek_info = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px))
        .push_decoder_from_source(&mut shim_seek, &mut sink_seek, &pref)
        .expect("seekable neutral RGB16 + [Gray8, RGB8] must succeed at 8 B/px");
    assert_eq!(
        seek_info.native_format.layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );

    use zencodec::decode::StreamingDecode as _;
    let mut stream_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px))
        .streaming_decoder(Cow::Borrowed(&avif_neutral_grid), &pref)
        .expect("streaming neutral RGB16 + [Gray8, RGB8] must succeed at 8 B/px");
    let mut streamed_rows = 0u32;
    while let Some((_y, strip)) = stream_ok.next_batch().expect("neutral GRAY8 strip") {
        assert_eq!(strip.format().layout(), PixelFormat::GRAY8_SRGB.layout());
        streamed_rows += strip.height();
    }
    assert_eq!(streamed_rows, h);

    let mut inc = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px))
        .dyn_incremental_decoder(&pref)
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif_neutral_grid.clone());
    let mut sink_inc = CollectSink::new();
    drive_from_read_at(
        &mut *inc,
        &mut src_inc,
        &mut sink_inc,
        None,
        DriveOptions::default(),
    )
    .expect("incremental neutral RGB16 + [Gray8, RGB8] must succeed at 8 B/px");
    assert_eq!(
        sink_inc.pixel_format().unwrap().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );

    let ctrl_budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px))
        .dyn_controlled_decoder(&pref, ctrl_budget.clone())
        .unwrap();
    let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src_ctrl = SliceReadAt::new(&avif_neutral_grid);
    let mut sink_ctrl = CollectSink::new();
    drive_from_read_at(
        &mut pdec,
        &mut src_ctrl,
        &mut sink_ctrl,
        None,
        DriveOptions::default(),
    )
    .expect("controlled neutral RGB16 + [Gray8, RGB8] must succeed at 8 B/px");
    assert_eq!(
        sink_ctrl.pixel_format().unwrap().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );
    drop(pdec);
    assert_eq!(ctrl_budget.reserved_bytes(), 0);
    assert_eq!(ctrl_budget.reserved_objects(), 0);
}

#[test]
fn iden_wrapped_grid_shorter_final_strip_drops_previous_before_alloc() {
    // 2x4 grid (`600x300` RGB8 = 540,000 B, stitched + 1 tile = 607,500 B) wrapped in `iden`
    // (`irot(0)`). `strip_h = 64`, so rows 0..256 allocate `600x64x3 = 115,200 B` and the
    // shorter final strip (`44` rows) needs `600x44x3 = 79,200 B`.
    // Dropping the old strip BEFORE allocating the shorter final strip keeps peak at
    // `540,000 + 115,200 = 655,200 B` (vs `540,000 + 115,200 + 79,200 = 734,400 B` if both coexisted).
    let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
    let anim_p = AvifParser::from_bytes(&anim).unwrap();
    let tile_bytes = anim_p.primary_data().unwrap().into_owned();
    let av1c = anim_p.av1_config().cloned().unwrap();

    let grid_desc = grid_descriptor(2, 4, 600, 300);
    let avif_2x4_iden = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &grid_desc);
            let props = iprp_box(
                &[
                    prop_ispe(600, 300),
                    prop_ispe(150, 150),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                    prop_irot(0),
                ],
                &[
                    (1, &[(1, false), (4, false), (5, true)]),
                    (2, &[(1, false), (4, false), (5, true)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                    (4, &[(2, false), (3, true), (4, false)]),
                    (5, &[(2, false), (3, true), (4, false)]),
                    (6, &[(2, false), (3, true), (4, false)]),
                    (7, &[(2, false), (3, true), (4, false)]),
                    (8, &[(2, false), (3, true), (4, false)]),
                    (9, &[(2, false), (3, true), (4, false)]),
                    (10, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[
                iref_single(b"dimg", 1, &[2]),
                iref_single(b"dimg", 2, &[3, 4, 5, 6, 7, 8, 9, 10]),
            ]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 2,
                    method: 1,
                    extents: vec![(0, 0, grid_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 4,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 5,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 6,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 7,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 8,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 9,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 10,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iden"),
                    infe_v2(2, b"grid"),
                    infe_v2(3, b"av01"),
                    infe_v2(4, b"av01"),
                    infe_v2(5, b"av01"),
                    infe_v2(6, b"av01"),
                    infe_v2(7, b"av01"),
                    infe_v2(8, b"av01"),
                    infe_v2(9, b"av01"),
                    infe_v2(10, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));
    let mut sink_below = CollectSink::new();
    let err = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(655_199))
        .push_decoder(Cow::Borrowed(&avif_2x4_iden), &mut sink_below, &[])
        .unwrap_err();
    assert_eq!(err.error().category(), expected_cat);

    let mut sink_ok = CollectSink::new();
    let info = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(655_200))
        .push_decoder(Cow::Borrowed(&avif_2x4_iden), &mut sink_ok, &[])
        .expect("655,200 B fits retained raster + 1 strip across shorter final strip");
    assert_eq!((info.width, info.height), (600, 300));
    assert_eq!(sink_ok.bytes().len(), 600 * 300 * 3);
}

#[test]
fn neutral_16bit_iovl_with_gray8_rgb8_fallback_succeeds_at_8bpp_seekable_and_coro() {
    // Neutral 10-bit monochrome `iovl` (`192x128`, `px = 24,576`, composite fill `[0,0,0,MAX]`,
    // two `96x64` mono layers -> `canvas + layer = 6.75 * px <= 8 * px`).
    // Requested as `[GRAY8, RGB8]`: pre-composite optimistic check (`8 B/px`) admits compositing,
    // post-composite checks actual neutrality (`true`) and negotiates `GRAY8` at `8 * px`!
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = p.primary_data().unwrap().into_owned();
    let av1c = p.av1_config().cloned().unwrap();
    let ispe = p.spatial_extents().unwrap();
    let (lw, lh) = (ispe.width, ispe.height);
    let (w, h) = (lw * 2, lh * 2);
    let iovl_desc = iovl_descriptor(
        0,
        [0, 0, 0, u16::MAX],
        w,
        h,
        &[(0, 0), (lw as i32, lh as i32)],
    );

    let avif_iovl = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),
                    prop_ispe(lw, lh),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (3, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iovl"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let px = u64::from(w) * u64::from(h);
    let pref = [PixelFormat::GRAY8_SRGB, PixelFormat::RGB8_SRGB];
    let expected_cat = zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
        zencodec::errors::LimitKind::Memory,
    ));

    // At `8 * px - 1`, seekable MUST reject (`RGB16 + Gray16 = 8 * px`).
    let mut shim_below = ReadAtShim(SpyReadAt::new(avif_iovl.clone()));
    let mut sink_below = CollectSink::new();
    let err_below = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px - 1))
        .push_decoder_from_source(&mut shim_below, &mut sink_below, &pref)
        .unwrap_err();
    use zencodec::CodecErrorExt as _;
    assert_eq!(err_below.error_category(), Some(expected_cat));

    // At `8 * px`, seekable, incremental, and controlled MUST ALL succeed!
    let mut shim_seek = ReadAtShim(SpyReadAt::new(avif_iovl.clone()));
    let mut sink_seek = CollectSink::new();
    let seek_info = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px))
        .push_decoder_from_source(&mut shim_seek, &mut sink_seek, &pref)
        .expect("seekable neutral RGB16 overlay + [Gray8, RGB8] must succeed at 8 B/px");
    assert_eq!(
        seek_info.native_format.layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );

    let mut inc = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px))
        .dyn_incremental_decoder(&pref)
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif_iovl.clone());
    let mut sink_inc = CollectSink::new();
    drive_from_read_at(
        &mut *inc,
        &mut src_inc,
        &mut sink_inc,
        None,
        DriveOptions::default(),
    )
    .expect("incremental neutral RGB16 overlay + [Gray8, RGB8] must succeed at 8 B/px");

    assert_eq!(
        sink_inc.pixel_format().unwrap().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );

    let ctrl_budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(8 * px))
        .dyn_controlled_decoder(&pref, ctrl_budget.clone())
        .unwrap();
    let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src_ctrl = SliceReadAt::new(&avif_iovl);
    let mut sink_ctrl = CollectSink::new();
    drive_from_read_at(
        &mut pdec,
        &mut src_ctrl,
        &mut sink_ctrl,
        None,
        DriveOptions::default(),
    )
    .expect("controlled neutral RGB16 overlay + [Gray8, RGB8] must succeed at 8 B/px");
    assert_eq!(
        sink_ctrl.pixel_format().unwrap().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );
    drop(pdec);
    assert_eq!(ctrl_budget.reserved_bytes(), 0);
    assert_eq!(ctrl_budget.reserved_objects(), 0);
}

#[test]
fn mixed_bitdepth_iovl_8bit_then_10bit_preserves_16bit_in_coro() {
    // `iovl` with 8-bit layer 0 + 10-bit layer 1: probe inspects only layer 0 (8-bit),
    // while compositing promotes the canvas to 16-bit (`RGB16`). With no format preference (`&[]`),
    // both `seekable` and `incremental` coroutine paths MUST preserve 16-bit precision (`RGB16`)
    // instead of converting back to `RGB8`.
    let mono8 = std::fs::read("tests/vectors/zenavif/mono_gradient_8b_full.avif").unwrap();
    let p8 = AvifParser::from_bytes(&mono8).unwrap();
    let tile8 = p8.primary_data().unwrap().into_owned();
    let av1c8 = p8.av1_config().cloned().unwrap();
    let ispe8 = p8.spatial_extents().unwrap();

    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p10 = AvifParser::from_bytes(&mono10).unwrap();
    let tile10 = p10.primary_data().unwrap().into_owned();
    let av1c10 = p10.av1_config().cloned().unwrap();
    let ispe10 = p10.spatial_extents().unwrap();

    let (w0, h0) = (ispe8.width, ispe8.height);
    let (w1, h1) = (ispe10.width, ispe10.height);
    let (w, h) = (w0.max(w1) * 2, h0.max(h1));
    let iovl_desc = iovl_descriptor(0, [0, 0, 0, u16::MAX], w, h, &[(0, 0), (w0 as i32, 0)]);
    let combined_mdat = [tile8.as_slice(), tile10.as_slice()].concat();

    let avif_mixed = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),                // 1
                    prop_ispe(w0, h0),              // 2
                    prop_av1c(&av1c8),              // 3
                    prop_ispe(w1, h1),              // 4
                    prop_av1c(&av1c10),             // 5
                    prop_colr_nclx(1, 13, 6, true), // 6
                ],
                &[
                    (1, &[(1, false), (3, false), (6, false)]),
                    (2, &[(2, false), (3, true), (6, false)]),
                    (3, &[(4, false), (5, true), (6, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile8.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off + tile8.len() as u64, tile10.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iovl"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &combined_mdat,
    );

    let mut shim_seek = ReadAtShim(SpyReadAt::new(avif_mixed.clone()));
    let mut sink_seek = CollectSink::new();
    let seek_info = AvifDecoderConfig::new()
        .job()
        .push_decoder_from_source(&mut shim_seek, &mut sink_seek, &[])
        .expect("seekable mixed 8b+10b iovl must decode");
    assert_eq!(
        seek_info.native_format.layout(),
        PixelFormat::RGB16_SRGB.layout()
    );

    let mut inc = AvifDecoderConfig::new()
        .job()
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif_mixed.clone());
    let mut sink_inc = CollectSink::new();
    drive_from_read_at(
        &mut *inc,
        &mut src_inc,
        &mut sink_inc,
        None,
        DriveOptions::default(),
    )
    .expect("incremental mixed 8b+10b iovl must decode");
    assert_eq!(
        sink_inc.pixel_format().unwrap().layout(),
        PixelFormat::RGB16_SRGB.layout(),
        "incremental coroutine path must preserve 16-bit precision for 8b+10b iovl"
    );
    assert_eq!(sink_inc.bytes(), sink_seek.bytes());

    // Controlled decode also sees `RGB16` from composite overlay metadata and preserves
    // 16-bit precision end-to-end without truncation.
    let ctrl_budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&[], ctrl_budget.clone())
        .unwrap();
    let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src_ctrl = SliceReadAt::new(&avif_mixed);
    let mut sink_ctrl = CollectSink::new();
    drive_from_read_at(
        &mut pdec,
        &mut src_ctrl,
        &mut sink_ctrl,
        None,
        DriveOptions::default(),
    )
    .expect("controlled mixed 8b+10b iovl must decode");
    assert_eq!(
        sink_ctrl.pixel_format().unwrap().layout(),
        PixelFormat::RGB16_SRGB.layout(),
        "controlled coroutine path must preserve 16-bit precision for 8b+10b iovl"
    );
    assert_eq!(sink_ctrl.bytes(), sink_seek.bytes());
    drop(pdec);
    assert_eq!(ctrl_budget.reserved_bytes(), 0);
    assert_eq!(ctrl_budget.reserved_objects(), 0);
}

#[test]
fn non_neutral_16bit_iovl_with_gray8_only_succeeds_when_native_fits() {
    // 256x128 10-bit `iovl` (monochrome metadata from `mono_gradient_10b_full.avif` 96x64 layer,
    // non-neutral colored `canvas_fill = [MAX, 0, 0, MAX]`).
    // Compositing peak = canvas (6 * px) + layer (1.125 * px) = 7.125 * px < 8 * px.
    // Requested as `[GRAY8]` ONLY: non-neutral `RGB16` retains native `RGB16` (`6 * px`), so
    // `7.5 * px` fits native retention without failing preflight on the unverified `8 * px` Gray path.
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = p.primary_data().unwrap().into_owned();
    let av1c = p.av1_config().cloned().unwrap();
    let ispe = p.spatial_extents().unwrap();
    let (lw, lh) = (ispe.width, ispe.height);
    let (w, h) = (256u32, 128u32);
    let px = u64::from(w) * u64::from(h);
    let iovl_desc = iovl_descriptor(0, [u16::MAX, 0, 0, u16::MAX], w, h, &[(0, 0)]);
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),                // 1
                    prop_ispe(lw, lh),              // 2
                    prop_av1c(&av1c),               // 3 (monochrome: true)
                    prop_colr_nclx(1, 13, 6, true), // 4
                ],
                &[
                    (1, &[(1, false), (3, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"iovl"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let pref = [PixelFormat::GRAY8_SRGB];
    let limit = px * 7 + px / 2; // 7.5 B/px (< 8 B/px Gray collapse peak!)

    let mut shim_seek = ReadAtShim(SpyReadAt::new(avif.clone()));
    let mut sink_seek = CollectSink::new();
    let seek_info = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(limit))
        .push_decoder_from_source(&mut shim_seek, &mut sink_seek, &pref)
        .expect(
            "seekable non-neutral RGB16 overlay + [Gray8] must fit native retention below 8 B/px",
        );
    assert_eq!(
        seek_info.native_format.layout(),
        PixelFormat::RGB16_SRGB.layout()
    );

    let mut inc = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(limit))
        .dyn_incremental_decoder(&pref)
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif);
    let mut sink_inc = CollectSink::new();
    drive_from_read_at(
        &mut *inc,
        &mut src_inc,
        &mut sink_inc,
        None,
        DriveOptions::default(),
    )
    .expect(
        "incremental non-neutral RGB16 overlay + [Gray8] must fit native retention below 8 B/px",
    );
    assert_eq!(
        sink_inc.pixel_format().unwrap().layout(),
        PixelFormat::RGB16_SRGB.layout()
    );
    assert_eq!(sink_inc.bytes(), sink_seek.bytes());
}

#[test]
fn controlled_gray8_overlay_opaque_mono_covering_colored_fill_succeeds() {
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = p.primary_data().unwrap().into_owned();
    let av1c = p.av1_config().cloned().unwrap();
    let ispe = p.spatial_extents().unwrap();
    let (lw, lh) = (ispe.width, ispe.height);
    let pref = [PixelFormat::GRAY8_SRGB];

    // Case 1: single opaque 10-bit monochrome layer covering a colored canvas fill (`96x64`).
    let iovl_1 = iovl_descriptor(0, [u16::MAX, 0, 0, u16::MAX], lw, lh, &[(0, 0)]);
    let avif_1 = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_1);
            let props = iprp_box(
                &[
                    prop_ispe(lw, lh),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (2, false), (3, false)]),
                    (2, &[(1, false), (2, true), (3, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_1.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"iovl"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let ctrl_budget1 = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl1 = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&pref, ctrl_budget1.clone())
        .unwrap();
    let mut pdec1 = PolicyDecoder::new(ctrl1, PolicySet::new());
    let mut src1 = SliceReadAt::new(&avif_1);
    let mut sink1 = CollectSink::new();
    drive_from_read_at(
        &mut pdec1,
        &mut src1,
        &mut sink1,
        None,
        DriveOptions::default(),
    )
    .expect("controlled [Gray8] with opaque mono layer covering colored fill must succeed");
    assert_eq!(
        sink1.pixel_format().unwrap().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );
    drop(pdec1);
    assert_eq!(ctrl_budget1.reserved_bytes(), 0);

    // Case 2: two half-width opaque 10-bit monochrome layers side-by-side covering a colored
    // canvas fill (`192x64`). Even if preflight conservatively adopts `RGB16`, controlled decode
    // must succeed consistently with its adopted format instead of failing post-composite.
    let iovl_2 = iovl_descriptor(
        0,
        [u16::MAX, 0, 0, u16::MAX],
        lw * 2,
        lh,
        &[(0, 0), (lw as i32, 0)],
    );
    let avif_2 = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_2);
            let props = iprp_box(
                &[
                    prop_ispe(lw * 2, lh),
                    prop_ispe(lw, lh),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (3, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_2.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iovl"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let ctrl_budget2 = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl2 = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&pref, ctrl_budget2.clone())
        .unwrap();
    let mut pdec2 = PolicyDecoder::new(ctrl2, PolicySet::new());
    let mut src2 = SliceReadAt::new(&avif_2);
    let mut sink2 = CollectSink::new();
    drive_from_read_at(
        &mut pdec2,
        &mut src2,
        &mut sink2,
        None,
        DriveOptions::default(),
    )
    .expect(
        "controlled [Gray8] with multi-layer opaque mono covering colored fill must not reject",
    );
    assert!(matches!(
        sink2.pixel_format().unwrap().layout(),
        l if l == PixelFormat::GRAY8_SRGB.layout() || l == PixelFormat::RGB16_SRGB.layout()
    ));
    drop(pdec2);
    assert_eq!(ctrl_budget2.reserved_bytes(), 0);
}

#[test]
fn mixed_bitdepth_iovl_prefer_8bit_budgets_3bpp_canvas() {
    // 8-bit layer 0 + small 10-bit layer 1 on a 384x192 (`px = 73,728`) canvas.
    // With `prefer_8bit(true)`, the compositor allocates an 8-bit `RGB8` canvas (`3 * px = 221,184 B`)
    // plus one small 96x64 layer (`<= 55,296 B`), well under `5 * px = 368,640 B < 6 * px`!
    let mono8 = std::fs::read("tests/vectors/zenavif/mono_gradient_8b_full.avif").unwrap();
    let p8 = AvifParser::from_bytes(&mono8).unwrap();
    let tile8 = p8.primary_data().unwrap().into_owned();
    let av1c8 = p8.av1_config().cloned().unwrap();
    let ispe8 = p8.spatial_extents().unwrap();

    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p10 = AvifParser::from_bytes(&mono10).unwrap();
    let tile10 = p10.primary_data().unwrap().into_owned();
    let av1c10 = p10.av1_config().cloned().unwrap();
    let ispe10 = p10.spatial_extents().unwrap();

    let (w, h) = (384u32, 192u32);
    let px = u64::from(w) * u64::from(h);
    let iovl_desc = iovl_descriptor(
        0,
        [0, 0, 0, u16::MAX],
        w,
        h,
        &[(0, 0), (ispe8.width as i32, 0)],
    );
    let combined_mdat = [tile8.as_slice(), tile10.as_slice()].concat();

    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),
                    prop_ispe(ispe8.width, ispe8.height),
                    prop_av1c(&av1c8),
                    prop_ispe(ispe10.width, ispe10.height),
                    prop_av1c(&av1c10),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (3, false), (6, false)]),
                    (2, &[(2, false), (3, true), (6, false)]),
                    (3, &[(4, false), (5, true), (6, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile8.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off + tile8.len() as u64, tile10.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iovl"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &combined_mdat,
    );

    let limit = 5 * px; // strictly < 6 * px (`RGB16` canvas)
    let mut cfg = AvifDecoderConfig::new();
    *cfg.inner_mut() = cfg.inner().clone().prefer_8bit(true);

    let mut shim_seek = ReadAtShim(SpyReadAt::new(avif.clone()));
    let mut sink_seek = CollectSink::new();
    let seek_info = cfg
        .clone()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(limit))
        .push_decoder_from_source(&mut shim_seek, &mut sink_seek, &[])
        .expect("prefer_8bit mixed iovl must budget 3 B/px canvas");
    assert_eq!(
        seek_info.native_format.layout(),
        PixelFormat::RGB8_SRGB.layout()
    );

    let mut inc = cfg
        .clone()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_memory(limit))
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut src_inc = SpyReadAt::new(avif);
    let mut sink_inc = CollectSink::new();
    drive_from_read_at(
        &mut *inc,
        &mut src_inc,
        &mut sink_inc,
        None,
        DriveOptions::default(),
    )
    .expect("incremental prefer_8bit mixed iovl must budget 3 B/px canvas");
    assert_eq!(
        sink_inc.pixel_format().unwrap().layout(),
        PixelFormat::RGB8_SRGB.layout()
    );
    assert_eq!(sink_inc.bytes(), sink_seek.bytes());
}

#[test]
fn controlled_gray8_two_opaque_mono_layers_covering_colored_fill_with_1bpp_output_cap() {
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = p.primary_data().unwrap().into_owned();
    let av1c = p.av1_config().cloned().unwrap();
    let ispe = p.spatial_extents().unwrap();
    let (lw, lh) = (ispe.width, ispe.height);
    let (w, h) = (lw * 2, lh);
    let px = u64::from(w) * u64::from(h);
    let pref = [PixelFormat::GRAY8_SRGB];

    // Two half-width opaque 10-bit monochrome layers (left + right) covering a colored
    // `canvas_fill_value`: joint 2D coverage guarantees neutral `Gray8` output, so controlled
    // decode adopts `Gray8` (`1 B/px`) cleanly and fits `.with_max_output(1 * px)`.
    let iovl_desc = iovl_descriptor(
        0,
        [u16::MAX, 0, 0, u16::MAX],
        w,
        h,
        &[(0, 0), (lw as i32, 0)],
    );
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),
                    prop_ispe(lw, lh),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &[
                    (1, &[(1, false), (3, false), (4, false)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                    (3, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2, 3])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 3,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[
                    infe_v2(1, b"iovl"),
                    infe_v2(2, b"av01"),
                    infe_v2(3, b"av01"),
                ]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let ctrl_budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_output(px))
        .dyn_controlled_decoder(&pref, ctrl_budget.clone())
        .unwrap();
    let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src = SliceReadAt::new(&avif);
    let mut sink = CollectSink::new();
    drive_from_read_at(&mut pdec, &mut src, &mut sink, None, DriveOptions::default()).expect(
        "controlled [Gray8] with two opaque mono layers covering colored fill must adopt Gray8 and pass 1 B/px cap",
    );
    assert_eq!(
        sink.pixel_format().unwrap().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );
    assert_eq!(sink.bytes().len(), px as usize);
    drop(pdec);
    assert_eq!(ctrl_budget.reserved_bytes(), 0);
    assert_eq!(ctrl_budget.reserved_objects(), 0);
}

#[test]
fn controlled_gray8_65_opaque_mono_layers_with_neutral_fill_succeeds_1bpp() {
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = p.primary_data().unwrap().into_owned();
    let av1c = p.av1_config().cloned().unwrap();
    let ispe = p.spatial_extents().unwrap();
    let (lw, lh) = (ispe.width, ispe.height);
    let px = u64::from(lw) * u64::from(lh);
    let pref = [PixelFormat::GRAY8_SRGB];

    let n_layers = 65usize;
    let offsets = vec![(0i32, 0i32); n_layers];
    let iovl_desc = iovl_descriptor(0, [0, 0, 0, u16::MAX], lw, lh, &offsets);
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let mut assocs = vec![(1u16, [(1u8, false), (2, false), (3, false)].as_slice())];
            let mut layer_entries = Vec::with_capacity(n_layers + 1);
            layer_entries.push(infe_v2(1, b"iovl"));
            let mut dimg_targets = Vec::with_capacity(n_layers);
            let mut iloc_specs = Vec::with_capacity(n_layers + 1);
            iloc_specs.push(IlocItemSpec {
                item_id: 1,
                method: 1,
                extents: vec![(0, 0, iovl_desc.len() as u64)],
            });
            for k in 0..n_layers {
                let id = (k + 2) as u16;
                layer_entries.push(infe_v2(id, b"av01"));
                dimg_targets.push(id);
                assocs.push((id, &[(1u8, false), (2, true), (3, false)]));
                iloc_specs.push(IlocItemSpec {
                    item_id: id,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                });
            }
            let props = iprp_box(
                &[
                    prop_ispe(lw, lh),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                ],
                &assocs,
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &dimg_targets)]);
            let iloc = iloc_v1_u32(&iloc_specs);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&layer_entries),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let ctrl_budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_output(px))
        .dyn_controlled_decoder(&pref, ctrl_budget.clone())
        .unwrap();
    let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src = SliceReadAt::new(&avif);
    let mut sink = CollectSink::new();
    drive_from_read_at(&mut pdec, &mut src, &mut sink, None, DriveOptions::default()).expect(
        "controlled [Gray8] with 65 mono layers over neutral fill must adopt Gray8 and pass 1 B/px cap",
    );
    assert_eq!(
        sink.pixel_format().unwrap().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );
    assert_eq!(sink.bytes().len(), px as usize);
    drop(pdec);
    assert_eq!(ctrl_budget.reserved_bytes(), 0);
}

#[test]
fn controlled_gray8_opaque_mono_covering_outer_clap_over_colored_fill_1bpp() {
    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = p.primary_data().unwrap().into_owned();
    let av1c = p.av1_config().cloned().unwrap();
    let ispe = p.spatial_extents().unwrap();
    let (lw, lh) = (ispe.width, ispe.height); // 96x64
    let (w, h) = (lw * 2, lh); // 192x64 colored canvas
    let crop_px = u64::from(lw) * u64::from(lh);
    let pref = [PixelFormat::GRAY8_SRGB];

    // Colored fill covers `(0..w, 0..h)`, opaque mono layer covers only the right half `(lw..w, 0..lh)`,
    // and outer `clap` crops to the right half (`x = lw, width = lw, height = lh`) -> `horizOff = (lw/2)/1`.
    let iovl_desc = iovl_descriptor(0, [u16::MAX, 0, 0, u16::MAX], w, h, &[(lw as i32, 0)]);
    let clap_prop = prop_clap(lw, 1, lh, 1, (lw / 2) as i32, 1, 0, 1);
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            let props = iprp_box(
                &[
                    prop_ispe(w, h),
                    prop_ispe(lw, lh),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                    clap_prop.clone(),
                ],
                &[
                    (1, &[(1, false), (3, false), (4, false), (5, true)]),
                    (2, &[(2, false), (3, true), (4, false)]),
                ],
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &[2])]);
            let iloc = iloc_v1_u32(&[
                IlocItemSpec {
                    item_id: 1,
                    method: 1,
                    extents: vec![(0, 0, iovl_desc.len() as u64)],
                },
                IlocItemSpec {
                    item_id: 2,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                },
            ]);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&[infe_v2(1, b"iovl"), infe_v2(2, b"av01")]),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    let ctrl_budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_output(crop_px))
        .dyn_controlled_decoder(&pref, ctrl_budget.clone())
        .unwrap();
    let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src = SliceReadAt::new(&avif);
    let mut sink = CollectSink::new();
    drive_from_read_at(&mut pdec, &mut src, &mut sink, None, DriveOptions::default()).expect(
        "controlled [Gray8] with opaque mono covering outer clap rect must adopt Gray8 and pass 1 B/px cap",
    );
    assert_eq!(
        sink.pixel_format().unwrap().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );
    assert_eq!(sink.bytes().len(), crop_px as usize);
    drop(pdec);
    assert_eq!(ctrl_budget.reserved_bytes(), 0);
}

#[test]
fn controlled_gray8_1000_nested_opaque_mono_layers_and_non_gray_pref_fast() {
    use enough::{Stop, StopReason};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingStop {
        checks: AtomicUsize,
        cancel_after: usize,
    }
    impl CountingStop {
        fn new(cancel_after: usize) -> Self {
            Self {
                checks: AtomicUsize::new(0),
                cancel_after,
            }
        }
        fn count(&self) -> usize {
            self.checks.load(Ordering::Relaxed)
        }
    }
    impl Stop for CountingStop {
        fn check(&self) -> Result<(), StopReason> {
            let n = self.checks.fetch_add(1, Ordering::Relaxed) + 1;
            if n >= self.cancel_after {
                Err(StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }

    let mono10 = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let p = AvifParser::from_bytes(&mono10).unwrap();
    let tile_bytes = p.primary_data().unwrap().into_owned();
    let av1c = p.av1_config().cloned().unwrap();
    let ispe = p.spatial_extents().unwrap();
    let (lw, lh) = (ispe.width, ispe.height); // 96x64
    assert!(lw == 96 && lh == 64);

    // Build a 256x256 colored canvas covered at the bottom by 12 `96x64` tiles,
    // plus 988 staggered opaque monochrome `96x64` layers across `(x, y)` offsets
    // with coprime steps `(17, 13) mod 240`, creating >200 distinct X intervals
    // and >200 distinct Y bands (total 1,000 layers).
    let (cw, ch) = (256u32, 256u32);
    let px = u64::from(cw) * u64::from(ch);
    let n_layers = 1000usize;
    let mut offsets = Vec::with_capacity(n_layers);
    for &y in &[0i32, 64, 128, 192] {
        for &x in &[0i32, 96, 160] {
            offsets.push((x, y));
        }
    }
    for k in 0..(n_layers - offsets.len()) {
        offsets.push((((k * 17) % 240) as i32, ((k * 13) % 240) as i32));
    }
    assert_eq!(offsets.len(), n_layers);

    let iovl_desc = iovl_descriptor(0, [u16::MAX, 0, 0, u16::MAX], cw, ch, &offsets);
    let avif = assemble_avif_with_mdat(
        |mdat_off| {
            let idat_box = plain_box(b"idat", &iovl_desc);
            // Property 1: canvas `ispe(cw, ch)` for `iovl` item 1
            // Property 2: `av1C` for layers
            // Property 3: `colr` nclx
            // Property 4: layer `ispe(lw, lh)` (`96x64`) matching the actual AV1 payload
            let mut assocs = vec![(1u16, [(1u8, false), (2, false), (3, false)].as_slice())];
            let mut layer_entries = Vec::with_capacity(n_layers + 1);
            layer_entries.push(infe_v2(1, b"iovl"));
            let mut dimg_targets = Vec::with_capacity(n_layers);
            let mut iloc_specs = Vec::with_capacity(n_layers + 1);
            iloc_specs.push(IlocItemSpec {
                item_id: 1,
                method: 1,
                extents: vec![(0, 0, iovl_desc.len() as u64)],
            });
            for k in 0..n_layers {
                let id = (k + 2) as u16;
                layer_entries.push(infe_v2(id, b"av01"));
                dimg_targets.push(id);
                assocs.push((id, &[(4u8, false), (2, true), (3, false)]));
                iloc_specs.push(IlocItemSpec {
                    item_id: id,
                    method: 0,
                    extents: vec![(0, mdat_off, tile_bytes.len() as u64)],
                });
            }
            let props = iprp_box(
                &[
                    prop_ispe(cw, ch),
                    prop_av1c(&av1c),
                    prop_colr_nclx(1, 13, 6, true),
                    prop_ispe(lw, lh),
                ],
                &assocs,
            );
            let iref = iref_box(&[iref_single(b"dimg", 1, &dimg_targets)]);
            let iloc = iloc_v1_u32(&iloc_specs);
            [
                hdlr_pict(),
                pitm_v0(1),
                iinf_v0(&layer_entries),
                iref,
                iloc,
                props,
                idat_box,
            ]
            .concat()
        },
        &tile_bytes,
    );

    // 1. `[RGB8, Gray8]` selects `RGB8` first on an sRGB `RGB16` overlay, so the
    //    planner skips `overlay_opaque_mono_covers_canvas` completely.
    //    Measure the no-sweep check baseline by rejecting at `max_output(1)`.
    let stop_rgb_first = Arc::new(CountingStop::new(usize::MAX));
    let budget_skip = StorageBudget::new(64 * 1024 * 1024, 1024);
    let ctrl_skip = AvifDecoderConfig::new()
        .job()
        .with_pulse(zencodec::SharedPulse::new(
            zencodec::how_far::StopOnly::new(stop_rgb_first.clone()),
        ))
        .with_limits(zencodec::ResourceLimits::default().with_max_output(1))
        .dyn_controlled_decoder(
            &[PixelFormat::RGB8_SRGB, PixelFormat::GRAY8_SRGB],
            budget_skip.clone(),
        )
        .unwrap();
    let mut pdec_skip = PolicyDecoder::new(ctrl_skip, PolicySet::new());
    let mut src_skip = SliceReadAt::new(&avif);
    let mut sink_skip = CollectSink::new();
    let skip_err = drive_from_read_at(
        &mut pdec_skip,
        &mut src_skip,
        &mut sink_skip,
        None,
        DriveOptions::default(),
    )
    .expect_err("max_output(1) must reject after header adoption");
    let skip_msg = skip_err.to_string().to_lowercase();
    assert!(
        skip_msg.contains("limit") || skip_msg.contains("output"),
        "expected ResourceLimit rejection (not cancellation), got: {skip_err}"
    );
    drop(pdec_skip);
    assert_eq!(budget_skip.reserved_bytes(), 0);
    let baseline_no_sweep_checks = stop_rgb_first.count();

    // 2. `[Gray8]` runs the >200-band sweep during `build_decode_plan` before `max_output(1)`.
    let stop_gray_full = Arc::new(CountingStop::new(usize::MAX));
    let budget_full_checks = StorageBudget::new(64 * 1024 * 1024, 1024);
    let ctrl_full_checks = AvifDecoderConfig::new()
        .job()
        .with_pulse(zencodec::SharedPulse::new(
            zencodec::how_far::StopOnly::new(stop_gray_full.clone()),
        ))
        .with_limits(zencodec::ResourceLimits::default().with_max_output(1))
        .dyn_controlled_decoder(&[PixelFormat::GRAY8_SRGB], budget_full_checks.clone())
        .unwrap();
    let mut pdec_full_checks = PolicyDecoder::new(ctrl_full_checks, PolicySet::new());
    let mut src_full_checks = SliceReadAt::new(&avif);
    let mut sink_full_checks = CollectSink::new();
    let _ = drive_from_read_at(
        &mut pdec_full_checks,
        &mut src_full_checks,
        &mut sink_full_checks,
        None,
        DriveOptions::default(),
    )
    .expect_err("max_output(1) must reject after sweep");
    drop(pdec_full_checks);
    assert_eq!(budget_full_checks.reserved_bytes(), 0);
    let rect_loop_checks = n_layers.div_ceil(64);
    let full_sweep_checks = stop_gray_full.count();
    let band_checks = full_sweep_checks
        .saturating_sub(baseline_no_sweep_checks)
        .saturating_sub(rect_loop_checks);
    assert!(
        band_checks > 150,
        "staggered 1000-layer sweep must check stop across >150 Y bands (baseline={baseline_no_sweep_checks}, rect_loop={rect_loop_checks}, full={full_sweep_checks}, bands={band_checks})"
    );

    // 3. Mid-band cancellation: set `cancel_after` strictly past the rectangle
    //    collection loop (`baseline + rect_loop + 50`) so cancellation fires inside
    //    the Y-band loop before header adoption succeeds.
    let cancel_after = baseline_no_sweep_checks + rect_loop_checks + 50;
    let stop_gray = Arc::new(CountingStop::new(cancel_after));
    let budget_cancel = StorageBudget::new(64 * 1024 * 1024, 1024);
    let ctrl_cancel = AvifDecoderConfig::new()
        .job()
        .with_pulse(zencodec::SharedPulse::new(
            zencodec::how_far::StopOnly::new(stop_gray.clone()),
        ))
        .with_limits(zencodec::ResourceLimits::default().with_max_output(px))
        .dyn_controlled_decoder(&[PixelFormat::GRAY8_SRGB], budget_cancel.clone())
        .unwrap();
    let mut pdec_cancel = PolicyDecoder::new(ctrl_cancel, PolicySet::new());
    let mut src_cancel = SliceReadAt::new(&avif);
    let mut sink_cancel = CollectSink::new();
    let cancel_err = drive_from_read_at(
        &mut pdec_cancel,
        &mut src_cancel,
        &mut sink_cancel,
        None,
        DriveOptions::default(),
    )
    .expect_err("staggered >150-band sweep must honor cooperative Stop cancellation mid-band");
    assert!(
        sink_cancel.pixel_format().is_none(),
        "cancellation must fire inside build_decode_plan before sink adoption"
    );
    assert_eq!(stop_gray.count(), cancel_after);
    let cancel_msg = cancel_err.to_string().to_lowercase();
    assert!(
        cancel_msg.contains("cancel"),
        "expected cancellation error, got: {cancel_err}"
    );
    drop(pdec_cancel);
    assert_eq!(budget_cancel.reserved_bytes(), 0);

    // 4. Full decode with `[Gray8]` completes quickly and passes the `1 B/px` cap.
    let budget_gray = StorageBudget::new(64 * 1024 * 1024, 1024);
    let ctrl_gray = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_output(px))
        .dyn_controlled_decoder(&[PixelFormat::GRAY8_SRGB], budget_gray.clone())
        .unwrap();
    let mut pdec_gray = PolicyDecoder::new(ctrl_gray, PolicySet::new());
    let mut src_gray = SliceReadAt::new(&avif);
    let mut sink_gray = CollectSink::new();
    drive_from_read_at(
        &mut pdec_gray,
        &mut src_gray,
        &mut sink_gray,
        None,
        DriveOptions::default(),
    )
    .expect("1000 staggered mono layers with [Gray8] must succeed under 1 B/px cap");
    assert_eq!(
        sink_gray.pixel_format().unwrap().layout(),
        PixelFormat::GRAY8_SRGB.layout()
    );
    assert_eq!(sink_gray.bytes().len(), px as usize);
    drop(pdec_gray);
    assert_eq!(budget_gray.reserved_bytes(), 0);

    // 4. Full decode with `[RGB8, Gray8]` produces `RGB8_SRGB`.
    let budget_rgb = StorageBudget::new(64 * 1024 * 1024, 1024);
    let ctrl_rgb = AvifDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::default().with_max_output(px * 3))
        .dyn_controlled_decoder(
            &[PixelFormat::RGB8_SRGB, PixelFormat::GRAY8_SRGB],
            budget_rgb.clone(),
        )
        .unwrap();
    let mut pdec_rgb = PolicyDecoder::new(ctrl_rgb, PolicySet::new());
    let mut src_rgb = SliceReadAt::new(&avif);
    let mut sink_rgb = CollectSink::new();
    drive_from_read_at(
        &mut pdec_rgb,
        &mut src_rgb,
        &mut sink_rgb,
        None,
        DriveOptions::default(),
    )
    .expect("1000 staggered mono layers with [RGB8, Gray8] must decode RGB8");
    assert_eq!(
        sink_rgb.pixel_format().unwrap().layout(),
        PixelFormat::RGB8_SRGB.layout()
    );
    drop(pdec_rgb);
    assert_eq!(budget_rgb.reserved_bytes(), 0);
}
