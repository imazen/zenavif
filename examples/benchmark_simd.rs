//! Benchmark SIMD vs scalar libyuv

#[cfg(zenavif_dev)]
mod dev {
    use archmage::prelude::*;
    use std::time::Instant;
    use zenavif::yuv_convert::{YuvMatrix, YuvRange};
    use zenavif::yuv_convert_libyuv;

    // Per-ISA kernel + token, aliased so the benchmark body is arch-agnostic.
    // See examples/accuracy_check.rs for the same pattern and why it exists.
    #[cfg(target_arch = "x86_64")]
    use zenavif::yuv_convert_libyuv_simd::yuv420_to_rgb8_simd as yuv420_to_rgb8_tier;
    #[cfg(target_arch = "x86_64")]
    type TierToken = Desktop64;
    #[cfg(target_arch = "aarch64")]
    use zenavif::yuv_convert_libyuv_simd::yuv420_to_rgb8_simd_neon as yuv420_to_rgb8_tier;
    #[cfg(target_arch = "aarch64")]
    type TierToken = NeonToken;

    pub fn main() {
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            println!("benchmark_simd: no per-ISA SIMD tier for this target");
            return;
        }
        let Some(token) = TierToken::summon() else {
            println!("benchmark_simd: host has no SIMD tier for this kernel");
            return;
        };

        let width = 1920;
        let height = 1080;

        // Create test data
        let mut y_plane = vec![0u8; width * height];
        let mut u_plane = vec![0u8; (width / 2) * (height / 2)];
        let mut v_plane = vec![0u8; (width / 2) * (height / 2)];

        for (i, val) in y_plane.iter_mut().enumerate() {
            *val = ((i * 17) % 256) as u8;
        }
        for (i, val) in u_plane.iter_mut().enumerate() {
            *val = ((i * 37 + 64) % 256) as u8;
        }
        for (i, val) in v_plane.iter_mut().enumerate() {
            *val = ((i * 53 + 128) % 256) as u8;
        }

        println!("Benchmarking {}x{} YUV420 to RGB8", width, height);
        println!();

        // Warm up
        let _ = yuv_convert_libyuv::yuv420_to_rgb8(
            &y_plane,
            width,
            &u_plane,
            width / 2,
            &v_plane,
            width / 2,
            width,
            height,
            YuvRange::Full,
            YuvMatrix::Bt709,
        )
        .unwrap();
        let _ = yuv420_to_rgb8_tier(
            token,
            &y_plane,
            width,
            &u_plane,
            width / 2,
            &v_plane,
            width / 2,
            width,
            height,
            YuvRange::Full,
            YuvMatrix::Bt709,
        )
        .unwrap();

        // Benchmark scalar
        let iterations = 100;
        let start = Instant::now();
        for _ in 0..iterations {
            let _ = yuv_convert_libyuv::yuv420_to_rgb8(
                &y_plane,
                width,
                &u_plane,
                width / 2,
                &v_plane,
                width / 2,
                width,
                height,
                YuvRange::Full,
                YuvMatrix::Bt709,
            )
            .unwrap();
        }
        let scalar_time = start.elapsed();
        let scalar_ms = scalar_time.as_secs_f64() * 1000.0 / iterations as f64;

        // Benchmark SIMD
        let start = Instant::now();
        for _ in 0..iterations {
            let _ = yuv420_to_rgb8_tier(
                token,
                &y_plane,
                width,
                &u_plane,
                width / 2,
                &v_plane,
                width / 2,
                width,
                height,
                YuvRange::Full,
                YuvMatrix::Bt709,
            )
            .unwrap();
        }
        let simd_time = start.elapsed();
        let simd_ms = simd_time.as_secs_f64() * 1000.0 / iterations as f64;

        println!(
            "Scalar:  {:.3} ms  ({:.1} Mpixels/s)",
            scalar_ms,
            (width * height) as f64 / scalar_ms / 1000.0
        );
        println!(
            "SIMD:    {:.3} ms  ({:.1} Mpixels/s)",
            simd_ms,
            (width * height) as f64 / simd_ms / 1000.0
        );
        println!();
        println!("Speedup: {:.2}x", scalar_ms / simd_ms);

        // Verify accuracy
        let scalar_result = yuv_convert_libyuv::yuv420_to_rgb8(
            &y_plane,
            width,
            &u_plane,
            width / 2,
            &v_plane,
            width / 2,
            width,
            height,
            YuvRange::Full,
            YuvMatrix::Bt709,
        )
        .unwrap();
        let simd_result = yuv420_to_rgb8_tier(
            token,
            &y_plane,
            width,
            &u_plane,
            width / 2,
            &v_plane,
            width / 2,
            width,
            height,
            YuvRange::Full,
            YuvMatrix::Bt709,
        )
        .unwrap();

        let mut mismatches = 0;
        for i in 0..(width * height) {
            let s = scalar_result.buf()[i];
            let v = simd_result.buf()[i];
            if s.r != v.r || s.g != v.g || s.b != v.b {
                mismatches += 1;
                if mismatches <= 5 {
                    println!(
                        "Mismatch at pixel {}: scalar=({},{},{}), simd=({},{},{})",
                        i, s.r, s.g, s.b, v.r, v.g, v.b
                    );
                }
            }
        }

        if mismatches > 0 {
            println!("\n❌ {} pixels differ!", mismatches);
        } else {
            println!("\n✅ SIMD matches scalar perfectly!");
        }
    }
}

#[cfg(zenavif_dev)]
fn main() {
    dev::main();
}

#[cfg(not(zenavif_dev))]
fn main() {
    eprintln!("run with RUSTFLAGS='--cfg zenavif_dev' cargo run --example benchmark_simd");
    std::process::exit(1);
}
