//! Derived item transforms (`iden` multi-step chain) and image overlay
//! compositing (`iovl`, ISO/IEC 23008-12 § 6.6.2.4).

#![forbid(unsafe_code)]

use crate::alloc_util::AllocPref;
use crate::clap::CleanApertureCrop;
use crate::codec::orientation::avif_to_orientation;
use crate::error::{Error, Result};
use crate::image::ChromaSampling;
use enough::Stop;
use whereat::at;
use zenavif_parse::{AV1Config, ImageOverlay, ItemTransform, SparseAvifMeta};
use zenpixels::{PixelBuf, PixelFormat, SampleType};

/// Compute the composited canvas `(bit_depth, chroma_sampling)` across an
/// overlay's layers without mutating or synthesizing container `av1C` metadata.
pub(crate) fn overlay_composite_depth_and_chroma<'a>(
    primary_av1c: Option<&'a AV1Config>,
    layers: impl Iterator<Item = Option<std::borrow::Cow<'a, AV1Config>>>,
) -> (Option<u8>, Option<ChromaSampling>) {
    let mut max_depth: Option<u8> = None;
    let mut all_mono: Option<bool> = None;
    let mut color_chroma: Option<ChromaSampling> = None;
    for cfg in layers.flatten() {
        max_depth = Some(max_depth.map_or(cfg.bit_depth, |d| d.max(cfg.bit_depth)));
        if cfg.monochrome {
            all_mono.get_or_insert(true);
        } else {
            all_mono = Some(false);
            if color_chroma.is_none() {
                color_chroma = Some(chroma_from_av1c(&cfg));
            }
        }
    }
    let chroma = match all_mono {
        Some(true) => Some(ChromaSampling::Monochrome),
        Some(false) => color_chroma,
        None => primary_av1c.map(chroma_from_av1c),
    };
    let bit_depth = max_depth.or_else(|| primary_av1c.map(|c| c.bit_depth));
    (bit_depth, chroma)
}

#[inline]
fn chroma_from_av1c(cfg: &AV1Config) -> ChromaSampling {
    if cfg.monochrome {
        ChromaSampling::Monochrome
    } else if cfg.chroma_subsampling_x != 0 && cfg.chroma_subsampling_y != 0 {
        ChromaSampling::Cs420
    } else if cfg.chroma_subsampling_x != 0 {
        ChromaSampling::Cs422
    } else {
        ChromaSampling::Cs444
    }
}

/// Invert `meta`'s outer `pre_transforms` and `clap` back into `iovl` canvas
/// coordinates `(x0, y0, x1, y1)`, falling back to the full canvas if no crop
/// applies or if an outer `clap` is deferred/invalid.
fn overlay_visible_canvas_rect(meta: &SparseAvifMeta, apply_clap: bool) -> (i64, i64, i64, i64) {
    let Some(ovl) = meta.overlay_config() else {
        return (0, 0, 0, 0);
    };
    let (cw, ch) = (ovl.output_width, ovl.output_height);
    if !apply_clap || (meta.clean_aperture().is_none() && meta.pre_transforms().is_empty()) {
        return (0, 0, i64::from(cw), i64::from(ch));
    }

    let mut steps = Vec::with_capacity(meta.pre_transforms().len());
    let (mut w, mut h) = (cw, ch);
    for tx in meta.pre_transforms() {
        let crop = match tx
            .clean_aperture
            .map(|c| CleanApertureCrop::resolve(w, h, c, None))
            .transpose()
        {
            Ok(c) => c,
            Err(_) => return (0, 0, i64::from(cw), i64::from(ch)),
        };
        let (post_cw, post_ch) = crop.map_or((w, h), |c| (c.width, c.height));
        let orient = avif_to_orientation(tx.rotation.as_ref(), tx.mirror.as_ref());
        (w, h) = orient.output_dimensions(post_cw, post_ch);
        steps.push((crop, orient, post_cw, post_ch));
    }

    let outer_crop = match meta
        .clean_aperture()
        .copied()
        .map(|c| CleanApertureCrop::resolve(w, h, c, None))
        .transpose()
    {
        Ok(c) => c,
        Err(_) => return (0, 0, i64::from(cw), i64::from(ch)),
    };

    let (mut vx0, mut vy0, mut vx1, mut vy1) = match outer_crop {
        Some(c) => (c.x, c.y, c.x + c.width, c.y + c.height),
        None => (0, 0, w, h),
    };
    for (crop, orient, post_cw, post_ch) in steps.into_iter().rev() {
        (vx0, vy0, vx1, vy1) = crate::codec::grid_crop::invert_orientation_rect(
            vx0, vy0, vx1, vy1, post_cw, post_ch, orient,
        );
        if let Some(c) = crop {
            vx0 = vx0.saturating_add(c.x);
            vy0 = vy0.saturating_add(c.y);
            vx1 = vx1.saturating_add(c.x);
            vy1 = vy1.saturating_add(c.y);
        }
    }
    (
        i64::from(vx0),
        i64::from(vy0),
        i64::from(vx1),
        i64::from(vy1),
    )
}

#[inline]
fn dsu_find(next: &mut [usize], mut i: usize) -> usize {
    while next[i] != i {
        next[i] = next[next[i]];
        i = next[i];
    }
    i
}

/// Returns `true` when an `iovl`'s visible post-`clap` canvas pixels are guaranteed
/// neutral if every monochrome layer decodes neutral (using top-down DSU interval
/// jumping per Y-band with cooperative `stop` cancellation and no fixed layer cap).
pub(crate) fn overlay_opaque_mono_covers_canvas(
    meta: &SparseAvifMeta,
    apply_clap: bool,
    stop: &(impl Stop + ?Sized),
) -> Result<bool> {
    let Some(ovl) = meta.overlay_config() else {
        return Ok(false);
    };
    let fill_neutral = ovl.canvas_fill_value[0] == ovl.canvas_fill_value[1]
        && ovl.canvas_fill_value[1] == ovl.canvas_fill_value[2];
    let layer_count = meta.overlay_layer_count();
    if fill_neutral && layer_count == 0 {
        return Ok(true);
    }

    let (vx0, vy0, vx1, vy1) = overlay_visible_canvas_rect(meta, apply_clap);
    if vx1 <= vx0 || vy1 <= vy0 {
        return Ok(false);
    }

    // Fast path: when canvas fill is neutral and every layer is monochrome, the
    // composited result is neutral regardless of layer count or geometry.
    if fill_neutral
        && (0..layer_count).all(|i| {
            meta.overlay_layer(i)
                .and_then(|l| l.av1_config().or_else(|| l.tile_av1_config()))
                .is_some_and(|c| c.monochrome)
        })
    {
        return Ok(true);
    }

    struct LayerRect {
        x0: i64,
        y0: i64,
        x1: i64,
        y1: i64,
        monochrome: bool,
        has_alpha: bool,
    }

    let mut rects = Vec::with_capacity(layer_count);
    let mut ys = Vec::with_capacity(2 + layer_count * 2);
    ys.push(vy0);
    ys.push(vy1);

    for i in 0..layer_count {
        if i % 64 == 0 {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        }
        let Some(layer) = meta.overlay_layer(i) else {
            return Ok(false);
        };
        let Some(av1c) = layer.av1_config().or_else(|| layer.tile_av1_config()) else {
            return Ok(false);
        };
        let raw_dims = layer
            .grid_config()
            .map(|g| (g.output_width, g.output_height))
            .filter(|&(w, h)| w > 0 && h > 0)
            .or_else(|| layer.spatial_extents().map(|s| (s.width, s.height)));
        let Ok(Some((lw, lh))) = overlay_layer_post_transform_dims(
            raw_dims,
            Some(av1c),
            layer.pre_transforms(),
            layer.clean_aperture().copied(),
            layer.rotation(),
            layer.mirror(),
            apply_clap,
        ) else {
            return Ok(false);
        };
        let (ox, oy) = ovl.layer_offsets.get(i).copied().unwrap_or((0, 0));
        let x0 = i64::from(ox).clamp(vx0, vx1);
        let y0 = i64::from(oy).clamp(vy0, vy1);
        let x1 = i64::from(ox).saturating_add(i64::from(lw)).clamp(vx0, vx1);
        let y1 = i64::from(oy).saturating_add(i64::from(lh)).clamp(vy0, vy1);
        if x1 > x0 && y1 > y0 {
            ys.push(y0);
            ys.push(y1);
            rects.push(LayerRect {
                x0,
                y0,
                x1,
                y1,
                monochrome: av1c.monochrome,
                has_alpha: layer.alpha_extents().is_some(),
            });
        }
    }

    if fill_neutral && rects.iter().all(|r| r.monochrome) {
        return Ok(true);
    }

    ys.sort_unstable();
    ys.dedup();
    let mut xs = Vec::new();
    let mut next = Vec::new();
    for band in ys.windows(2) {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        let (by0, by1) = (band[0], band[1]);
        if by1 <= by0 {
            continue;
        }
        xs.clear();
        xs.push(vx0);
        xs.push(vx1);
        for r in &rects {
            if r.y0 <= by0 && r.y1 >= by1 {
                xs.push(r.x0);
                xs.push(r.x1);
            }
        }
        xs.sort_unstable();
        xs.dedup();
        let nx = xs.len().saturating_sub(1);
        if nx == 0 {
            continue;
        }
        next.clear();
        next.extend(0..=nx);
        let mut remaining = nx;

        // Top-down DSU interval jumping: each horizontal cell in a Y-band is
        // visited at most once, and covering layers exit immediately.
        for r in rects.iter().rev() {
            if r.y0 > by0 || r.y1 < by1 {
                continue;
            }
            let ix0 = xs.partition_point(|&x| x < r.x0);
            let ix1 = xs.partition_point(|&x| x < r.x1);
            if !r.monochrome {
                if dsu_find(&mut next, ix0) < ix1 {
                    return Ok(false);
                }
            } else if !r.has_alpha {
                let target = dsu_find(&mut next, ix1);
                let mut idx = dsu_find(&mut next, ix0);
                while idx < ix1 {
                    let nxt = dsu_find(&mut next, idx + 1);
                    next[idx] = target;
                    remaining -= 1;
                    idx = nxt;
                }
                if remaining == 0 {
                    break;
                }
            }
        }
        if remaining > 0 && !fill_neutral {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Apply a single container transform step (`clap` -> `irot` -> `imir`) to pixels.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_outer_transform(
    mut pixels: PixelBuf,
    clean_aperture: Option<zenavif_parse::CleanAperture>,
    rotation: Option<zenavif_parse::ImageRotation>,
    mirror: Option<zenavif_parse::ImageMirror>,
    chroma: Option<ChromaSampling>,
    apply_clap: bool,
    alloc_pref: AllocPref,
    stop: &(impl Stop + ?Sized),
) -> Result<PixelBuf> {
    if apply_clap && let Some(clap) = clean_aperture {
        let crop = CleanApertureCrop::resolve(pixels.width(), pixels.height(), clap, chroma)?;
        pixels = crop.apply(pixels, alloc_pref, stop)?;
    }
    let orientation = avif_to_orientation(rotation.as_ref(), mirror.as_ref());
    if !orientation.is_identity() {
        pixels = crate::pixel::orient(&pixels, orientation)?;
    }
    Ok(pixels)
}

/// Apply a single container transform step (`clap` -> `irot` -> `imir`) to pixels.
pub(crate) fn apply_item_transform(
    pixels: PixelBuf,
    tx: &ItemTransform,
    chroma: Option<ChromaSampling>,
    apply_clap: bool,
    alloc_pref: AllocPref,
    stop: &(impl Stop + ?Sized),
) -> Result<PixelBuf> {
    apply_outer_transform(
        pixels,
        tx.clean_aperture,
        tx.rotation,
        tx.mirror,
        chroma,
        apply_clap,
        alloc_pref,
        stop,
    )
}

/// Apply all earlier `iden` transform steps (`pre_transforms`) in order.
pub(crate) fn apply_pre_transforms(
    mut pixels: PixelBuf,
    transforms: &[ItemTransform],
    chroma: Option<ChromaSampling>,
    apply_clap: bool,
    alloc_pref: AllocPref,
    stop: &(impl Stop + ?Sized),
) -> Result<PixelBuf> {
    for tx in transforms {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        pixels = apply_item_transform(pixels, tx, chroma, apply_clap, alloc_pref, stop)?;
    }
    Ok(pixels)
}

/// Compute output dimensions after applying a slice of `ItemTransform` steps.
pub(crate) fn apply_transforms_to_dims(
    mut width: u32,
    mut height: u32,
    transforms: &[ItemTransform],
    chroma: ChromaSampling,
    apply_clap: bool,
) -> Result<(u32, u32)> {
    for tx in transforms {
        let (cw, ch, _) =
            CleanApertureCrop::resolve_dims(width, height, tx.clean_aperture, chroma, apply_clap)?;
        let orientation = avif_to_orientation(tx.rotation.as_ref(), tx.mirror.as_ref());
        (width, height) = orientation.output_dimensions(cw, ch);
    }
    Ok((width, height))
}

#[inline]
fn scale_u16_to_u8(v: u16) -> u8 {
    ((u32::from(v) * 255 + 32767) / 65535) as u8
}

#[inline]
fn read_row_rgba_u16(row: &[u8], x: usize, is_u16: bool, channels: usize) -> [u16; 4] {
    if is_u16 {
        let base = x * channels * 2;
        let read_u16 = |idx: usize| -> u16 { u16::from_ne_bytes([row[idx], row[idx + 1]]) };
        match channels {
            1 => {
                let g = read_u16(base);
                [g, g, g, u16::MAX]
            }
            3 => [
                read_u16(base),
                read_u16(base + 2),
                read_u16(base + 4),
                u16::MAX,
            ],
            4 => [
                read_u16(base),
                read_u16(base + 2),
                read_u16(base + 4),
                read_u16(base + 6),
            ],
            _ => [0, 0, 0, u16::MAX],
        }
    } else {
        let base = x * channels;
        match channels {
            1 => {
                let g = u16::from(row[base]) * 257;
                [g, g, g, u16::MAX]
            }
            3 => [
                u16::from(row[base]) * 257,
                u16::from(row[base + 1]) * 257,
                u16::from(row[base + 2]) * 257,
                u16::MAX,
            ],
            4 => [
                u16::from(row[base]) * 257,
                u16::from(row[base + 1]) * 257,
                u16::from(row[base + 2]) * 257,
                u16::from(row[base + 3]) * 257,
            ],
            _ => [0, 0, 0, u16::MAX],
        }
    }
}

#[inline]
fn read_row_rgba_u8(row: &[u8], x: usize, is_u16: bool, channels: usize) -> [u8; 4] {
    if is_u16 {
        let [r, g, b, a] = read_row_rgba_u16(row, x, true, channels);
        [
            scale_u16_to_u8(r),
            scale_u16_to_u8(g),
            scale_u16_to_u8(b),
            scale_u16_to_u8(a),
        ]
    } else {
        let base = x * channels;
        match channels {
            1 => {
                let g = row[base];
                [g, g, g, 255]
            }
            3 => [row[base], row[base + 1], row[base + 2], 255],
            4 => [row[base], row[base + 1], row[base + 2], row[base + 3]],
            _ => [0, 0, 0, 255],
        }
    }
}

#[inline]
fn blend_straight_over(src: u64, sa: u64, dst: u64, da: u64, max_v: u64) -> (u64, u64) {
    let inv_sa = max_v - sa;
    let num_a = sa * max_v + da * inv_sa;
    if num_a == 0 {
        return (0, 0);
    }
    let out_c = (src * sa * max_v + dst * da * inv_sa + num_a / 2) / num_a;
    let out_a = (num_a + max_v / 2) / max_v;
    (out_c.min(max_v), out_a.min(max_v))
}

/// Check whether an `iovl` layer placement rectangle `[h_off .. h_off + lw) x [v_off .. v_off + lh)`
/// is completely outside the `[0 .. output_width) x [0 .. output_height)` canvas.
pub(crate) fn is_iovl_rect_off_canvas(
    overlay: &ImageOverlay,
    layer_idx: usize,
    layer_w: u32,
    layer_h: u32,
) -> bool {
    let Some(&(h_off, v_off)) = overlay.layer_offsets.get(layer_idx) else {
        return true;
    };
    let x0 = i64::from(h_off);
    let y0 = i64::from(v_off);
    let dst_x0 = x0.max(0);
    let dst_y0 = y0.max(0);
    let dst_x1 = x0
        .saturating_add(i64::from(layer_w))
        .min(i64::from(overlay.output_width));
    let dst_y1 = y0
        .saturating_add(i64::from(layer_h))
        .min(i64::from(overlay.output_height));
    dst_x0 >= dst_x1 || dst_y0 >= dst_y1
}

fn av1c_chroma(
    av1c: Option<&zenavif_parse::AV1Config>,
    pre_transforms: &[ItemTransform],
    outer_clap: Option<zenavif_parse::CleanAperture>,
    apply_clap: bool,
) -> Option<ChromaSampling> {
    let has_any_clap = apply_clap
        && (outer_clap.is_some() || pre_transforms.iter().any(|t| t.clean_aperture.is_some()));
    if let Some(c) = av1c {
        Some(if c.monochrome {
            ChromaSampling::Monochrome
        } else if c.chroma_subsampling_x != 0 && c.chroma_subsampling_y != 0 {
            ChromaSampling::Cs420
        } else if c.chroma_subsampling_x != 0 {
            ChromaSampling::Cs422
        } else {
            ChromaSampling::Cs444
        })
    } else if !has_any_clap {
        Some(ChromaSampling::Cs444)
    } else {
        None
    }
}

struct TransformPeakAcc {
    cur_w: u32,
    cur_h: u32,
    cur_bytes: u64,
    peak_bytes: u64,
    out_bpp: u64,
    chroma: Option<ChromaSampling>,
}

impl TransformPeakAcc {
    fn account_clap(
        &mut self,
        clap: Option<zenavif_parse::CleanAperture>,
        apply_clap: bool,
    ) -> Result<()> {
        if !apply_clap {
            return Ok(());
        }
        let Some(clap_val) = clap else {
            return Ok(());
        };
        if let Some(ch) = self.chroma {
            let (nw, nh, crop) =
                CleanApertureCrop::resolve_dims(self.cur_w, self.cur_h, Some(clap_val), ch, true)?;
            if crop.is_some_and(|c| {
                c.x != 0 || c.y != 0 || c.width != self.cur_w || c.height != self.cur_h
            }) {
                let next_bytes = u64::from(nw)
                    .saturating_mul(u64::from(nh))
                    .saturating_mul(self.out_bpp);
                self.peak_bytes = self
                    .peak_bytes
                    .max(self.cur_bytes.saturating_add(next_bytes));
                self.cur_w = nw;
                self.cur_h = nh;
                self.cur_bytes = next_bytes;
            }
        } else {
            self.peak_bytes = self.peak_bytes.max(self.cur_bytes.saturating_mul(2));
        }
        Ok(())
    }

    fn account_orient(
        &mut self,
        rot: Option<&zenavif_parse::ImageRotation>,
        mir: Option<&zenavif_parse::ImageMirror>,
    ) {
        let ori = avif_to_orientation(rot, mir);
        if !ori.is_identity() {
            let (nw, nh) = ori.output_dimensions(self.cur_w, self.cur_h);
            let next_bytes = u64::from(nw)
                .saturating_mul(u64::from(nh))
                .saturating_mul(self.out_bpp);
            self.peak_bytes = self
                .peak_bytes
                .max(self.cur_bytes.saturating_add(next_bytes));
            self.cur_w = nw;
            self.cur_h = nh;
            self.cur_bytes = next_bytes;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_transform_peak_bytes(
    rw: u32,
    rh: u32,
    out_bpp: u64,
    chroma: Option<ChromaSampling>,
    pre_transforms: &[ItemTransform],
    outer_clap: Option<zenavif_parse::CleanAperture>,
    outer_rot: Option<&zenavif_parse::ImageRotation>,
    outer_mir: Option<&zenavif_parse::ImageMirror>,
    apply_clap: bool,
) -> Result<u64> {
    let cur_bytes = u64::from(rw)
        .saturating_mul(u64::from(rh))
        .saturating_mul(out_bpp);
    let mut acc = TransformPeakAcc {
        cur_w: rw,
        cur_h: rh,
        cur_bytes,
        peak_bytes: cur_bytes,
        out_bpp,
        chroma,
    };

    for tx in pre_transforms {
        acc.account_clap(tx.clean_aperture, apply_clap)?;
        acc.account_orient(tx.rotation.as_ref(), tx.mirror.as_ref());
    }
    acc.account_clap(outer_clap, apply_clap)?;
    acc.account_orient(outer_rot, outer_mir);
    Ok(acc.peak_bytes)
}

/// Compute an overlay layer's post-transform dimensions `(w, h)` from container metadata,
/// validating all `clap` properties along the transform chain.
///
/// Returns `Ok(None)` if raw dimensions are missing or if `clap` chroma parity
/// cannot be checked without `av1C`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn overlay_layer_post_transform_dims(
    raw_dims: Option<(u32, u32)>,
    av1c: Option<&zenavif_parse::AV1Config>,
    pre_transforms: &[ItemTransform],
    outer_clap: Option<zenavif_parse::CleanAperture>,
    outer_rot: Option<&zenavif_parse::ImageRotation>,
    outer_mir: Option<&zenavif_parse::ImageMirror>,
    apply_clap: bool,
) -> Result<Option<(u32, u32)>> {
    let Some((rw, rh)) = raw_dims.filter(|&(w, h)| w > 0 && h > 0) else {
        return Ok(None);
    };
    let Some(chroma) = av1c_chroma(av1c, pre_transforms, outer_clap, apply_clap) else {
        return Ok(None);
    };
    let (w, h) = apply_transforms_to_dims(rw, rh, pre_transforms, chroma, apply_clap)?;
    let (w, h, _) = CleanApertureCrop::resolve_dims(w, h, outer_clap, chroma, apply_clap)?;
    let ori = avif_to_orientation(outer_rot, outer_mir);
    Ok(Some(ori.output_dimensions(w, h)))
}

pub(crate) fn check_iovl_memory_budget(max_memory_bytes: Option<u64>, bytes: u64) -> Result<()> {
    if let Some(limit) = max_memory_bytes
        && bytes > limit
    {
        return Err(at!(Error::ResourceLimit(format!(
            "iovl canvas requires {bytes} bytes, exceeding max_memory_bytes {limit}"
        ))));
    }
    Ok(())
}

/// Validate post-transform `iovl` layer placement (returning `true` when the
/// layer lies completely off-canvas and can be skipped) and enforce
/// `max_memory_bytes` against peak live layer bytes (conversion + downscale +
/// transforms) before decoding.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_iovl_layer_preflight(
    overlay: &ImageOverlay,
    layer_idx: usize,
    raw_dims: Option<(u32, u32)>,
    grid_dims: Option<(u32, u32)>,
    av1c: Option<&zenavif_parse::AV1Config>,
    pre_transforms: &[ItemTransform],
    outer_clap: Option<zenavif_parse::CleanAperture>,
    outer_rot: Option<&zenavif_parse::ImageRotation>,
    outer_mir: Option<&zenavif_parse::ImageMirror>,
    apply_clap: bool,
    has_alpha: bool,
    fallback_bit_depth: u8,
    prefer_8bit: bool,
    canvas_bytes: u64,
    max_memory_bytes: Option<u64>,
) -> Result<bool> {
    let post_dims = overlay_layer_post_transform_dims(
        raw_dims,
        av1c,
        pre_transforms,
        outer_clap,
        outer_rot,
        outer_mir,
        apply_clap,
    )?;
    if let Some((lw, lh)) = post_dims
        && is_iovl_rect_off_canvas(overlay, layer_idx, lw, lh)
    {
        return Ok(true);
    }
    if let Some((rw, rh)) = raw_dims.filter(|&(w, h)| w > 0 && h > 0) {
        let layer_bd = av1c.map_or(fallback_bit_depth, |c| c.bit_depth);
        let bpp_8 = if has_alpha { 4u64 } else { 3 };
        let bpp_16 = if has_alpha { 8u64 } else { 6 };
        let out_bpp = if layer_bd > 8 && !prefer_8bit {
            bpp_16
        } else {
            bpp_8
        };
        // 10/12-bit conversion always allocates the 16-bit raster first, then
        // `downscale_to_8bit` allocates the 8-bit raster while 16-bit is live.
        let conv_peak_bpp = if layer_bd > 8 {
            if prefer_8bit { bpp_16 + bpp_8 } else { bpp_16 }
        } else {
            bpp_8
        };
        let conv_peak_bytes = match grid_dims.filter(|&(r, c)| r > 0 && c > 0 && r * c > 1) {
            Some((rows, cols)) => {
                let stitched = u64::from(rw)
                    .saturating_mul(u64::from(rh))
                    .saturating_mul(out_bpp);
                let tile_w = u64::from(rw.div_ceil(cols));
                let tile_h = u64::from(rh.div_ceil(rows));
                stitched.saturating_add(tile_w.saturating_mul(tile_h).saturating_mul(conv_peak_bpp))
            }
            None => u64::from(rw)
                .saturating_mul(u64::from(rh))
                .saturating_mul(conv_peak_bpp),
        };
        let chroma = av1c_chroma(av1c, pre_transforms, outer_clap, apply_clap);
        let transform_peak_bytes = compute_transform_peak_bytes(
            rw,
            rh,
            out_bpp,
            chroma,
            pre_transforms,
            outer_clap,
            outer_rot,
            outer_mir,
            apply_clap,
        )?;
        let layer_peak_bytes = conv_peak_bytes.max(transform_peak_bytes);
        check_iovl_memory_budget(
            max_memory_bytes,
            canvas_bytes.saturating_add(layer_peak_bytes),
        )?;
    }
    Ok(false)
}

/// Enforce `max_memory_bytes` against the decoded AV1 frame dimensions before
/// converting YUV planes to RGB(A) (protecting against missing/mismatched `ispe`/`av1C`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_iovl_decoded_frame_budget(
    frame_w: u32,
    frame_h: u32,
    bit_depth: u8,
    has_alpha: bool,
    prefer_8bit: bool,
    canvas_bytes: u64,
    max_memory_bytes: Option<u64>,
) -> Result<()> {
    let bpp_8 = if has_alpha { 4u64 } else { 3 };
    let bpp_16 = if has_alpha { 8u64 } else { 6 };
    let conv_peak_bpp = if bit_depth > 8 {
        if prefer_8bit { bpp_16 + bpp_8 } else { bpp_16 }
    } else {
        bpp_8
    };
    let conv_peak_bytes = u64::from(frame_w)
        .saturating_mul(u64::from(frame_h))
        .saturating_mul(conv_peak_bpp);
    check_iovl_memory_budget(
        max_memory_bytes,
        canvas_bytes.saturating_add(conv_peak_bytes),
    )
}

/// Enforce `max_memory_bytes` before running `apply_pre_transforms` and
/// `apply_outer_transform` while `canvas` and source `layer_px` are both live.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_iovl_transform_budget(
    layer_w: u32,
    layer_h: u32,
    out_bpp: u64,
    chroma: Option<ChromaSampling>,
    pre_transforms: &[ItemTransform],
    outer_clap: Option<zenavif_parse::CleanAperture>,
    outer_rot: Option<&zenavif_parse::ImageRotation>,
    outer_mir: Option<&zenavif_parse::ImageMirror>,
    apply_clap: bool,
    canvas_bytes: u64,
    max_memory_bytes: Option<u64>,
) -> Result<()> {
    let transform_peak = compute_transform_peak_bytes(
        layer_w,
        layer_h,
        out_bpp,
        chroma,
        pre_transforms,
        outer_clap,
        outer_rot,
        outer_mir,
        apply_clap,
    )?;
    check_iovl_memory_budget(
        max_memory_bytes,
        canvas_bytes.saturating_add(transform_peak),
    )
}

/// Enforce `max_memory_bytes` for post-composite `iovl` stages in exact execution order:
/// 1. Any `pre_transforms` + `clean_aperture` on the composite canvas (`canvas_bpp`).
/// 2. Format negotiation (`canvas_fmt -> out_fmt`) or HDR reconstruction BEFORE orientation bake.
/// 3. Outer `irot`/`imir` orientation bake (`2 * out_bytes`) on the negotiated format.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_iovl_finalize_budget(
    canvas_w: u32,
    canvas_h: u32,
    canvas_fmt: &PixelFormat,
    pre_transforms: &[ItemTransform],
    outer_clap: Option<zenavif_parse::CleanAperture>,
    outer_rot: Option<&zenavif_parse::ImageRotation>,
    outer_mir: Option<&zenavif_parse::ImageMirror>,
    apply_clap: bool,
    bake_outer_orient: bool,
    reconstruct_hdr: bool,
    mono_source: bool,
    preferred: &[PixelFormat],
    verified_pixels: Option<&PixelBuf>,
    max_memory_bytes: Option<u64>,
) -> Result<()> {
    let canvas_bpp = canvas_fmt.layout().bytes_per_pixel() as u64;
    let pre_peak = compute_transform_peak_bytes(
        canvas_w,
        canvas_h,
        canvas_bpp,
        Some(ChromaSampling::Cs444),
        pre_transforms,
        outer_clap,
        None,
        None,
        apply_clap,
    )?;
    check_iovl_memory_budget(max_memory_bytes, pre_peak)?;

    let (tx_w, tx_h) = apply_transforms_to_dims(
        canvas_w,
        canvas_h,
        pre_transforms,
        ChromaSampling::Cs444,
        apply_clap,
    )?;
    let (post_w, post_h, _) =
        CleanApertureCrop::resolve_dims(tx_w, tx_h, outer_clap, ChromaSampling::Cs444, apply_clap)?;
    let post_bytes = u64::from(post_w)
        .saturating_mul(u64::from(post_h))
        .saturating_mul(canvas_bpp);

    let peak_for_neutral = |is_neutral: Option<bool>| -> u64 {
        let (convert_peak, out_bpp) = if reconstruct_hdr {
            let hdr_bytes = u64::from(post_w)
                .saturating_mul(u64::from(post_h))
                .saturating_mul(16);
            (post_bytes.saturating_add(hdr_bytes), 16)
        } else {
            crate::codec::negotiate::negotiate_peak_bytes_with_neutral(
                canvas_fmt,
                post_w,
                post_h,
                preferred,
                mono_source,
                is_neutral,
            )
        };
        let out_bytes = u64::from(post_w)
            .saturating_mul(u64::from(post_h))
            .saturating_mul(out_bpp);
        let orient_peak =
            if bake_outer_orient && !avif_to_orientation(outer_rot, outer_mir).is_identity() {
                out_bytes.saturating_mul(2)
            } else {
                out_bytes
            };
        convert_peak.max(orient_peak)
    };

    let finalize_peak = if !reconstruct_hdr
        && verified_pixels.is_none()
        && mono_source
        && canvas_fmt.layout() == zenpixels::SampleLayout::RGB16
    {
        // Pre-composite before layers exist: `can_collapse_neutral_rgb` has not run yet.
        // Admit if EITHER neutral collapse (`Some(true)`) OR non-neutral fallback/native
        // retention (`Some(false)`) fits `max_memory_bytes`; post-composite checks actual pixels.
        peak_for_neutral(Some(true)).min(peak_for_neutral(Some(false)))
    } else {
        let is_neutral = verified_pixels.and_then(|px| {
            (mono_source && px.format().layout() == zenpixels::SampleLayout::RGB16)
                .then(|| crate::codec::negotiate::can_collapse_neutral_rgb(px))
        });
        peak_for_neutral(is_neutral)
    };

    check_iovl_memory_budget(max_memory_bytes, finalize_peak)
}

fn compute_canvas_format(
    has_alpha: bool,
    output_16: bool,
    base_descriptor_hint: Option<&PixelFormat>,
) -> PixelFormat {
    let base_fmt = match (output_16, has_alpha) {
        (false, false) => PixelFormat::RGB8_SRGB,
        (false, true) => PixelFormat::RGBA8_SRGB,
        (true, false) => PixelFormat::RGB16_SRGB,
        (true, true) => PixelFormat::RGBA16_SRGB,
    };
    if let Some(hint) = base_descriptor_hint {
        PixelFormat::new(base_fmt.layout(), hint.color().clone()).unwrap_or(base_fmt)
    } else {
        base_fmt
    }
}

/// Incremental `iovl` canvas buffer that composites one decoded layer at a time
/// so peak memory is `canvas + 1 layer` instead of `canvas + N layers`.
pub(crate) struct IovlCanvas {
    overlay: ImageOverlay,
    base_descriptor_hint: Option<PixelFormat>,
    prefer_8bit: bool,
    alloc_pref: AllocPref,
    has_alpha: bool,
    output_16: bool,
    canvas_fmt: PixelFormat,
    dst_channels: usize,
    dst_bpp: usize,
    dst_stride: usize,
    canvas: Vec<u8>,
}

impl IovlCanvas {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        overlay: ImageOverlay,
        expected_layers: usize,
        base_descriptor_hint: Option<&PixelFormat>,
        initial_has_alpha: bool,
        initial_output_16: bool,
        prefer_8bit: bool,
        alloc_pref: AllocPref,
        max_memory_bytes: Option<u64>,
    ) -> Result<Self> {
        if expected_layers != overlay.layer_offsets.len() {
            return Err(at!(Error::Malformed(
                "iovl layer count does not match offset count",
            )));
        }
        let cw = overlay.output_width as usize;
        let ch = overlay.output_height as usize;
        if cw == 0 || ch == 0 {
            return Err(at!(Error::Malformed(
                "iovl output dimensions must be non-zero"
            )));
        }

        let has_alpha = overlay.canvas_fill_value[3] < u16::MAX || initial_has_alpha;
        let output_16 = !prefer_8bit && initial_output_16;
        let canvas_fmt = compute_canvas_format(has_alpha, output_16, base_descriptor_hint);
        let dst_channels = canvas_fmt.layout().channels();
        let dst_bpp = canvas_fmt.layout().bytes_per_pixel();
        let dst_stride = cw
            .checked_mul(dst_bpp)
            .ok_or_else(|| at!(Error::OutOfMemory))?;
        let total_bytes = ch
            .checked_mul(dst_stride)
            .ok_or_else(|| at!(Error::OutOfMemory))?;

        check_iovl_memory_budget(max_memory_bytes, total_bytes as u64)?;
        let mut canvas = crate::alloc_util::alloc_zeroed::<u8>(alloc_pref, true, total_bytes)?;

        if output_16 {
            let [r, g, b, a] = overlay.canvas_fill_value;
            let rn = r.to_ne_bytes();
            let gn = g.to_ne_bytes();
            let bn = b.to_ne_bytes();
            let an = a.to_ne_bytes();
            for px in canvas.chunks_exact_mut(dst_bpp) {
                px[0..2].copy_from_slice(&rn);
                px[2..4].copy_from_slice(&gn);
                px[4..6].copy_from_slice(&bn);
                if has_alpha {
                    px[6..8].copy_from_slice(&an);
                }
            }
        } else {
            let r = scale_u16_to_u8(overlay.canvas_fill_value[0]);
            let g = scale_u16_to_u8(overlay.canvas_fill_value[1]);
            let b = scale_u16_to_u8(overlay.canvas_fill_value[2]);
            let a = scale_u16_to_u8(overlay.canvas_fill_value[3]);
            for px in canvas.chunks_exact_mut(dst_bpp) {
                px[0] = r;
                px[1] = g;
                px[2] = b;
                if has_alpha {
                    px[3] = a;
                }
            }
        }

        Ok(Self {
            overlay,
            base_descriptor_hint: base_descriptor_hint.cloned(),
            prefer_8bit,
            alloc_pref,
            has_alpha,
            output_16,
            canvas_fmt,
            dst_channels,
            dst_bpp,
            dst_stride,
            canvas,
        })
    }

    pub(crate) fn byte_len(&self) -> u64 {
        self.canvas.len() as u64
    }

    pub(crate) fn dst_bpp(&self) -> usize {
        self.dst_bpp
    }

    pub(crate) fn canvas_fmt(&self) -> &PixelFormat {
        &self.canvas_fmt
    }

    fn upgrade_format_if_needed(
        &mut self,
        layer: &PixelBuf,
        max_memory_bytes: Option<u64>,
    ) -> Result<()> {
        let new_alpha = self.has_alpha || layer.format().layout().order().has_alpha_slot();
        let new_16 = self.output_16
            || (!self.prefer_8bit && matches!(layer.format().layout().sample(), SampleType::U16));
        if new_alpha == self.has_alpha && new_16 == self.output_16 {
            return Ok(());
        }
        let cw = self.overlay.output_width as usize;
        let ch = self.overlay.output_height as usize;
        let new_fmt = compute_canvas_format(new_alpha, new_16, self.base_descriptor_hint.as_ref());
        let new_channels = new_fmt.layout().channels();
        let new_bpp = new_fmt.layout().bytes_per_pixel();
        let new_stride = cw
            .checked_mul(new_bpp)
            .ok_or_else(|| at!(Error::OutOfMemory))?;
        let new_total = ch
            .checked_mul(new_stride)
            .ok_or_else(|| at!(Error::OutOfMemory))?;
        let layer_bytes = u64::from(layer.width())
            .saturating_mul(u64::from(layer.height()))
            .saturating_mul(layer.format().layout().bytes_per_pixel() as u64);
        check_iovl_memory_budget(
            max_memory_bytes,
            (self.canvas.len() as u64)
                .saturating_add(new_total as u64)
                .saturating_add(layer_bytes),
        )?;
        let mut upgraded = crate::alloc_util::alloc_zeroed::<u8>(self.alloc_pref, true, new_total)?;
        for (src_px, dst_px) in self
            .canvas
            .chunks_exact(self.dst_bpp)
            .zip(upgraded.chunks_exact_mut(new_bpp))
        {
            if new_16 {
                let [r, g, b, a] = if self.output_16 {
                    let r = u16::from_ne_bytes([src_px[0], src_px[1]]);
                    let g = u16::from_ne_bytes([src_px[2], src_px[3]]);
                    let b = u16::from_ne_bytes([src_px[4], src_px[5]]);
                    let a = if self.has_alpha {
                        u16::from_ne_bytes([src_px[6], src_px[7]])
                    } else {
                        u16::MAX
                    };
                    [r, g, b, a]
                } else {
                    let a = if self.has_alpha {
                        u16::from(src_px[3]) * 257
                    } else {
                        u16::MAX
                    };
                    [
                        u16::from(src_px[0]) * 257,
                        u16::from(src_px[1]) * 257,
                        u16::from(src_px[2]) * 257,
                        a,
                    ]
                };
                dst_px[0..2].copy_from_slice(&r.to_ne_bytes());
                dst_px[2..4].copy_from_slice(&g.to_ne_bytes());
                dst_px[4..6].copy_from_slice(&b.to_ne_bytes());
                if new_alpha {
                    dst_px[6..8].copy_from_slice(&a.to_ne_bytes());
                }
            } else {
                dst_px[0] = src_px[0];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[2];
                if new_alpha {
                    dst_px[3] = if self.has_alpha { src_px[3] } else { 255 };
                }
            }
        }
        self.has_alpha = new_alpha;
        self.output_16 = new_16;
        self.canvas_fmt = new_fmt;
        self.dst_channels = new_channels;
        self.dst_bpp = new_bpp;
        self.dst_stride = new_stride;
        self.canvas = upgraded;
        Ok(())
    }

    pub(crate) fn composite_layer(
        &mut self,
        layer_idx: usize,
        layer: &PixelBuf,
        max_memory_bytes: Option<u64>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<()> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        let Some(&(h_off, v_off)) = self.overlay.layer_offsets.get(layer_idx) else {
            return Err(at!(Error::Malformed(
                "iovl layer index exceeds offset count",
            )));
        };
        self.upgrade_format_if_needed(layer, max_memory_bytes)?;

        let cw_i = i64::from(self.overlay.output_width);
        let ch_i = i64::from(self.overlay.output_height);
        let lw = i64::from(layer.width());
        let lh = i64::from(layer.height());
        let x0 = i64::from(h_off);
        let y0 = i64::from(v_off);

        let dst_x0 = x0.max(0);
        let dst_y0 = y0.max(0);
        let dst_x1 = x0.saturating_add(lw).min(cw_i);
        let dst_y1 = y0.saturating_add(lh).min(ch_i);
        if dst_x0 >= dst_x1 || dst_y0 >= dst_y1 {
            return Ok(());
        }

        let src_x0 = (dst_x0 - x0) as usize;
        let src_y0 = (dst_y0 - y0) as usize;
        let copy_w = (dst_x1 - dst_x0) as usize;
        let copy_h = (dst_y1 - dst_y0) as usize;
        let dx0 = dst_x0 as usize;
        let dy0 = dst_y0 as usize;

        let src_layout = layer.format().layout();
        let src_is_u16 = matches!(src_layout.sample(), SampleType::U16);
        let src_channels = src_layout.channels();
        if !matches!(src_channels, 1 | 3 | 4) {
            return Err(at!(Error::Unsupported(
                "unsupported channel count in iovl layer",
            )));
        }
        let src_view = layer.as_view();

        for dy in 0..copy_h {
            let src_row = src_view.row((src_y0 + dy) as u32);
            let dst_row =
                &mut self.canvas[(dy0 + dy) * self.dst_stride..(dy0 + dy + 1) * self.dst_stride];
            for dx in 0..copy_w {
                let sx = src_x0 + dx;
                let dst_px_off = (dx0 + dx) * self.dst_bpp;
                if self.output_16 {
                    let [sr, sg, sb, sa] = read_row_rgba_u16(src_row, sx, src_is_u16, src_channels);
                    if sa == 0 {
                        continue;
                    }
                    if !self.has_alpha || sa == u16::MAX {
                        dst_row[dst_px_off..dst_px_off + 2].copy_from_slice(&sr.to_ne_bytes());
                        dst_row[dst_px_off + 2..dst_px_off + 4].copy_from_slice(&sg.to_ne_bytes());
                        dst_row[dst_px_off + 4..dst_px_off + 6].copy_from_slice(&sb.to_ne_bytes());
                        if self.dst_channels == 4 {
                            dst_row[dst_px_off + 6..dst_px_off + 8]
                                .copy_from_slice(&u16::MAX.to_ne_bytes());
                        }
                    } else {
                        let dr = u16::from_ne_bytes([dst_row[dst_px_off], dst_row[dst_px_off + 1]]);
                        let dg =
                            u16::from_ne_bytes([dst_row[dst_px_off + 2], dst_row[dst_px_off + 3]]);
                        let db =
                            u16::from_ne_bytes([dst_row[dst_px_off + 4], dst_row[dst_px_off + 5]]);
                        let da =
                            u16::from_ne_bytes([dst_row[dst_px_off + 6], dst_row[dst_px_off + 7]]);
                        let max_v = u64::from(u16::MAX);
                        let (or, out_a) = blend_straight_over(
                            u64::from(sr),
                            u64::from(sa),
                            u64::from(dr),
                            u64::from(da),
                            max_v,
                        );
                        let (og, _) = blend_straight_over(
                            u64::from(sg),
                            u64::from(sa),
                            u64::from(dg),
                            u64::from(da),
                            max_v,
                        );
                        let (ob, _) = blend_straight_over(
                            u64::from(sb),
                            u64::from(sa),
                            u64::from(db),
                            u64::from(da),
                            max_v,
                        );
                        dst_row[dst_px_off..dst_px_off + 2]
                            .copy_from_slice(&(or as u16).to_ne_bytes());
                        dst_row[dst_px_off + 2..dst_px_off + 4]
                            .copy_from_slice(&(og as u16).to_ne_bytes());
                        dst_row[dst_px_off + 4..dst_px_off + 6]
                            .copy_from_slice(&(ob as u16).to_ne_bytes());
                        dst_row[dst_px_off + 6..dst_px_off + 8]
                            .copy_from_slice(&(out_a as u16).to_ne_bytes());
                    }
                } else {
                    let [sr, sg, sb, sa] = read_row_rgba_u8(src_row, sx, src_is_u16, src_channels);
                    if sa == 0 {
                        continue;
                    }
                    if !self.has_alpha || sa == 255 {
                        dst_row[dst_px_off] = sr;
                        dst_row[dst_px_off + 1] = sg;
                        dst_row[dst_px_off + 2] = sb;
                        if self.dst_channels == 4 {
                            dst_row[dst_px_off + 3] = 255;
                        }
                    } else {
                        let dr = dst_row[dst_px_off];
                        let dg = dst_row[dst_px_off + 1];
                        let db = dst_row[dst_px_off + 2];
                        let da = dst_row[dst_px_off + 3];
                        let max_v = 255u64;
                        let (or, out_a) = blend_straight_over(
                            u64::from(sr),
                            u64::from(sa),
                            u64::from(dr),
                            u64::from(da),
                            max_v,
                        );
                        let (og, _) = blend_straight_over(
                            u64::from(sg),
                            u64::from(sa),
                            u64::from(dg),
                            u64::from(da),
                            max_v,
                        );
                        let (ob, _) = blend_straight_over(
                            u64::from(sb),
                            u64::from(sa),
                            u64::from(db),
                            u64::from(da),
                            max_v,
                        );
                        dst_row[dst_px_off] = or as u8;
                        dst_row[dst_px_off + 1] = og as u8;
                        dst_row[dst_px_off + 2] = ob as u8;
                        dst_row[dst_px_off + 3] = out_a as u8;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn into_pixel_buf(self) -> Result<PixelBuf> {
        PixelBuf::from_bytes(
            self.canvas,
            self.overlay.output_width,
            self.overlay.output_height,
            self.canvas_fmt,
        )
        .map_err(|_| at!(Error::OutOfMemory))
    }
}
