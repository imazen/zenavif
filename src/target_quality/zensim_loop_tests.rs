use super::*;
use crate::{ZensimLoopOptions, encode_rgb8_zensim_loop};
use almost_enough::Unstoppable;

#[path = "test_fixture.rs"]
mod fixture;

#[test]
fn low_target_lands_no_worse_than_the_secant_baseline() {
    // At low targets the quantized AV1 quality lattice can prevent convergence.
    // Compare both searches on the same research-B scale and budget, preserving
    // their distinct initial guesses. The public target API intentionally uses A.
    assert_eq!(
        zensim::ZensimProfile::codec_target(),
        zensim::ZensimProfile::B
    );
    let img = fixture::test_image(192, 192);
    let config = EncoderConfig::new().speed(8).threads(Some(1));
    let stop = StopToken::new(Unstoppable);
    let target = 35.0;
    let (tolerance, max_encodes) = (1.0, 8);

    // The private search accepts an oriented target score directly;
    // this callback explicitly supplies B scores.
    let baseline = search_target(
        target,
        Direction::Higher,
        &TargetOptions {
            tolerance,
            max_encodes,
            ..Default::default()
        },
        None,
        &stop,
        |q, trial_stop| {
            let encoded =
                encode_rgb8_once(img.as_ref(), &config.clone().quality(q), trial_stop.clone())?;
            let decoded = crate::decode_with(
                &encoded.avif_file,
                &DecoderConfig::new().prefer_8bit(true),
                trial_stop,
            )?;
            let pixels = decoded
                .try_as_imgref::<Rgb<u8>>()
                .expect("RGB8 secant reconstruction");
            let score = zensim::Zensim::new(zensim::ZensimProfile::B)
                .with_stop(trial_stop.clone())
                .compute(&img.as_ref(), &pixels)
                .expect("scalar B secant score")
                .score();
            Ok((encoded, score))
        },
    )
    .expect("secant baseline");

    let mut metric = zensim::zenpsy::ZenpsyMetric::new(zensim::ZensimProfile::B);
    let out = encode_rgb8_zensim_loop(
        img.as_ref(),
        &config,
        &mut metric,
        target,
        &ZensimLoopOptions {
            tolerance,
            max_encodes,
            ..Default::default()
        },
        stop,
    )
    .expect("zensim loop");

    let (loop_err, base_err) = ((out.score - target).abs(), (baseline.score - target).abs());
    assert!(
        loop_err <= base_err + 1e-6,
        "loop landed further from {target} than the secant baseline: \
         loop {:.3} (q {:.2}, {} encodes) vs baseline {:.3} (q {:.2}, {} encodes)",
        out.score,
        out.quality,
        out.encodes,
        baseline.score,
        baseline.quality,
        baseline.encodes
    );
    assert_eq!(out.converged, loop_err <= tolerance);
}
