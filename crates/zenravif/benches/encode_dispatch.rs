use zenbench::prelude::*;
use zenravif::{ColorModel, Encoder, Img, RGBA8};

fn make_textured_rgba(w: usize, h: usize) -> Vec<RGBA8> {
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let fx = (x as f32) * 0.17;
            let fy = (y as f32) * 0.23;
            let r = (128.0 + 90.0 * fx.sin() * (fy * 0.8).cos() + ((x ^ y) & 31) as f32)
                .clamp(0.0, 255.0) as u8;
            let g = (120.0 + 80.0 * (fx * 1.3 + 0.5).cos() + ((x.wrapping_mul(5) ^ y) & 31) as f32)
                .clamp(0.0, 255.0) as u8;
            let b = (110.0 + 95.0 * (fx + fy).sin() + ((y.wrapping_mul(7)) & 31) as f32)
                .clamp(0.0, 255.0) as u8;
            let a = if (x + y) % 19 == 0 { 180 } else { 240 };
            out.push(RGBA8::new(r, g, b, a));
        }
    }
    out
}

fn make_textured_gray(w: usize, h: usize) -> Vec<u8> {
    (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                let v = 128.0 + 85.0 * ((x as f32) * 0.19).sin() * ((y as f32) * 0.13).cos();
                (v as i32 + (((x * 7) ^ (y * 13)) & 31) as i32).clamp(0, 255) as u8
            })
        })
        .collect()
}

fn bench_encode_dispatch(suite: &mut Suite) {
    let (w, h) = (96usize, 64usize);
    let rgba: &'static [RGBA8] = Box::leak(make_textured_rgba(w, h).into_boxed_slice());
    let gray: &'static [u8] = Box::leak(make_textured_gray(w, h).into_boxed_slice());

    suite.group("zenravif_encode_96x64", |g| {
        g.throughput(Throughput::Elements((w * h) as u64));
        g.throughput_unit("px");
        if cfg!(debug_assertions) || std::env::args().any(|arg| arg == "--test") {
            let c = g.config();
            c.min_rounds(1).max_rounds(1);
            c.warmup_time(std::time::Duration::ZERO);
            c.min_iterations = 1;
            c.max_iterations = 1;
        }
        g.bench("rgba_ycbcr_alpha_s10", move |b| {
            let enc = Encoder::new()
                .with_quality(65.0)
                .with_speed(10)
                .with_num_threads(Some(1))
                .with_internal_color_model(ColorModel::YCbCr);
            b.iter(|| zenbench::black_box(enc.encode_rgba(Img::new(rgba, w, h)).unwrap()))
        });
        g.bench("gray8_s10", move |b| {
            let enc = Encoder::new()
                .with_quality(65.0)
                .with_speed(10)
                .with_num_threads(Some(1));
            b.iter(|| zenbench::black_box(enc.encode_gray8(Img::new(gray, w, h)).unwrap()))
        });
    });
}

zenbench::main!(bench_encode_dispatch);
