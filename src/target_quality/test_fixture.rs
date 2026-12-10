use imgref::ImgVec;
use rgb::Rgb;

/// Deterministic pseudo-random byte without a rand dependency (same mixer
/// as `tests/target_quality.rs`).
fn mix(x: u32, y: u32, salt: u32) -> u8 {
    let mut h = x.wrapping_mul(0x9E37_79B9) ^ y.wrapping_mul(0x85EB_CA6B) ^ salt;
    h ^= h >> 13;
    h = h.wrapping_mul(0xC2B2_AE35);
    (h >> 16) as u8
}

/// Structured content whose quality→score curve moves smoothly through the
/// mid range, with a deliberately NON-uniform error profile: the left half
/// is a smooth gradient (cheap, low error) and the right half is dense
/// texture (expensive, high error), so the diffmap has real spatial
/// structure for the pooling to find.
pub(super) fn test_image(w: usize, h: usize) -> ImgVec<Rgb<u8>> {
    let pixels = (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                let smooth = ((x * 200) / w.max(1)) as u8;
                if x * 2 < w {
                    Rgb {
                        r: smooth,
                        g: smooth.saturating_add(20),
                        b: 255 - smooth,
                    }
                } else {
                    let tex = mix(x as u32, y as u32, 11);
                    Rgb {
                        r: smooth.saturating_add(tex >> 1),
                        g: tex,
                        b: (255 - smooth).saturating_add(tex >> 2),
                    }
                }
            })
        })
        .collect();
    ImgVec::new(pixels, w, h)
}
