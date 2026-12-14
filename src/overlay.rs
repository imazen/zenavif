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
use zenavif_parse::{ImageOverlay, ItemTransform};
use zenpixels::{PixelBuf, PixelFormat, SampleType};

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

/// Composite decoded `iovl` layers onto a `canvas_fill_value`-initialized
/// canvas (ISO/IEC 23008-12 § 6.6.2.4) in `dimg` order with signed offset clipping.
pub(crate) fn composite_iovl(
    overlay: &ImageOverlay,
    layers: &[PixelBuf],
    base_descriptor_hint: Option<&PixelFormat>,
    prefer_8bit: bool,
    alloc_pref: AllocPref,
    stop: &(impl Stop + ?Sized),
) -> Result<PixelBuf> {
    if layers.len() != overlay.layer_offsets.len() {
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

    let has_alpha = overlay.canvas_fill_value[3] < u16::MAX
        || layers
            .iter()
            .any(|l| l.format().layout().order().has_alpha_slot());
    let output_16 = !prefer_8bit
        && layers
            .iter()
            .any(|l| matches!(l.format().layout().sample(), SampleType::U16));

    let base_fmt = match (output_16, has_alpha) {
        (false, false) => PixelFormat::RGB8_SRGB,
        (false, true) => PixelFormat::RGBA8_SRGB,
        (true, false) => PixelFormat::RGB16_SRGB,
        (true, true) => PixelFormat::RGBA16_SRGB,
    };
    let canvas_fmt = if let Some(hint) = base_descriptor_hint {
        PixelFormat::new(base_fmt.layout(), hint.color().clone()).unwrap_or(base_fmt)
    } else {
        base_fmt
    };
    let dst_channels = canvas_fmt.layout().channels();
    let dst_bpp = canvas_fmt.layout().bytes_per_pixel();
    let dst_stride = cw
        .checked_mul(dst_bpp)
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let total_bytes = ch
        .checked_mul(dst_stride)
        .ok_or_else(|| at!(Error::OutOfMemory))?;

    let mut canvas = crate::alloc_util::alloc_zeroed::<u8>(alloc_pref, true, total_bytes)?;

    // Initialize canvas with `canvas_fill_value` [R, G, B, A].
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

    let cw_i = i64::from(overlay.output_width);
    let ch_i = i64::from(overlay.output_height);

    for (layer, &(h_off, v_off)) in layers.iter().zip(overlay.layer_offsets.iter()) {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let lw = i64::from(layer.width());
        let lh = i64::from(layer.height());
        let x0 = i64::from(h_off);
        let y0 = i64::from(v_off);

        let dst_x0 = x0.max(0);
        let dst_y0 = y0.max(0);
        let dst_x1 = x0.saturating_add(lw).min(cw_i);
        let dst_y1 = y0.saturating_add(lh).min(ch_i);
        if dst_x0 >= dst_x1 || dst_y0 >= dst_y1 {
            continue;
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
            let dst_row = &mut canvas[(dy0 + dy) * dst_stride..(dy0 + dy + 1) * dst_stride];
            for dx in 0..copy_w {
                let sx = src_x0 + dx;
                let dst_px_off = (dx0 + dx) * dst_bpp;
                if output_16 {
                    let [sr, sg, sb, sa] = read_row_rgba_u16(src_row, sx, src_is_u16, src_channels);
                    if sa == 0 {
                        continue;
                    }
                    if !has_alpha || sa == u16::MAX {
                        dst_row[dst_px_off..dst_px_off + 2].copy_from_slice(&sr.to_ne_bytes());
                        dst_row[dst_px_off + 2..dst_px_off + 4].copy_from_slice(&sg.to_ne_bytes());
                        dst_row[dst_px_off + 4..dst_px_off + 6].copy_from_slice(&sb.to_ne_bytes());
                        if dst_channels == 4 {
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
                    if !has_alpha || sa == 255 {
                        dst_row[dst_px_off] = sr;
                        dst_row[dst_px_off + 1] = sg;
                        dst_row[dst_px_off + 2] = sb;
                        if dst_channels == 4 {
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
    }

    PixelBuf::from_bytes(
        canvas,
        overlay.output_width,
        overlay.output_height,
        canvas_fmt,
    )
    .map_err(|_| at!(Error::OutOfMemory))
}
