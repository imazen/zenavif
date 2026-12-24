//! zenav1-aom AVIF encode backend (`zenav1-aom-encode` feature, EXPERIMENTAL).
//!
//! Routes [`crate::encoder::encode_rgb8`] and [`crate::encoder::encode_gray8`]
//! through the pure-Rust libaom port
//! ([imazen/zenav1-aom](https://github.com/imazen/zenav1-aom), the
//! `crates/aom-encode` crate) when [`crate::Av1Backend::Zenav1Aom`] is
//! selected. Like the [`crate::encoder_svt_rs`] backend — and unlike the
//! zenravif backend, where zenravif itself muxes — this seam gets raw AV1 OBUs
//! back and muxes the AVIF container in-crate via `zenavif-serialize`.
//!
//! # Scope: KEY FRAME / STILL ONLY
//!
//! `aom_encode::key_frame::encode_key_frame` encodes **one** AV1 KEY frame and
//! returns one temporal unit. There is no inter prediction, no reference
//! management and no multi-frame state in that entry point, so this backend
//! implements stills and **refuses animation by name** — see
//! [`reject_aom_backend`](crate::encoder::reject_aom_backend). Nothing here
//! falls back to zenravif: the `backend` field is a contract, not a hint.
//!
//! Stills accept RGB and RGBA at 4:2:0, 4:2:2 and 4:4:4, plus monochrome.
//! RGB identity requires full-range 4:4:4. Alpha is a separate full-range
//! monochrome item. See `tests/aom_roundtrip_loss.rs` for agreement between
//! the support query and actual encoding.
//!
//! # Bit depth (wired 2026-09-03)
//!
//! The colour path codes 8, 10 and 12 bits; all three are byte-gated upstream.
//! The depth comes from [`crate::EncoderConfig::coded_bit_depth_bits`] — the
//! one resolver `validate`, every encode seam and `resolve_plan` share — so
//! [`crate::EncodeBitDepth::Auto`] (8-bit input -> 8, 16-bit input -> 10),
//! `::Ten` and `::Twelve` all land in [`admit`].
//!
//! For 4:2:0 the conversion uses [`crate::yuv_convert::rgbx_to_yuv420_u16`], the depth-generic
//! recipe the zenav1-svt seam already used: it quantizes at the OUTPUT depth,
//! so the 2x2 chroma average keeps fraction bits an 8-bit
//! quantize-then-widen would drop, and `FwdConsts::for_depth` shifts the studio
//! swing by `<< (depth - 8)` per H.273 (offset `16 << (d-8)`, span
//! `219 << (d-8)`).
//!
//! That includes 8-bit input at depth 8: the recipe there is arithmetically the
//! dedicated `rgb8_to_yuv420` u8 kernel (which is itself `FwdConsts::for_depth`
//! at 8), and `benchmarks/aom_bd8_identity_2026-09-03.*` measured 0 of 60 cells
//! changing between the two.
//!
//! 12-bit is AV1 **profile 2**: `KeyFrameConfig::profile()` returns 2 at that
//! depth, and `mux_aom` passes the depth to `zenavif-serialize`, which derives
//! the `av1C` `high_bitdepth` / `twelve_bit` flags and the `pixi` depth from it
//! and raises `seq_profile` to match (`aom_backend_12_bit_signals_profile_2`
//! reads all three back out of the box).
//!
//! # Colour signalling
//!
//! Colour conversion, the AV1 sequence header and the muxer share the
//! selected range. YCbCr uses BT.601, RGB uses the identity matrix and
//! monochrome leaves the matrix unspecified. The cross-backend tests in
//! `tests/encode_seam_regressions.rs` check the studio swing.
//!
//!
//! # Quality / speed mapping
//!
//! aomenc's own dials, not zenravif's fitted quality->quantizer curve:
//!
//! * quality 1..=100 -> `--cq-level` 63..=0, linear ([`quality_to_cq_level`]).
//!   Both ends are byte-gated upstream (`cq0` and `cq63` are sweep cells), so
//!   unlike the zenav1-svt seam there is no clamp away from the endpoint.
//!
//!   **`--cq-level 0` (quality 100) is coded-lossless** (`base_qindex == 0`,
//!   Walsh-Hadamard), and reconstructs the seam's 4:2:0 planes EXACTLY at 8,
//!   10 and 12 bits — gated with zero tolerance on both decoders by
//!   `aom_cq0_encodes_and_reconstructs_the_coded_planes_exactly`
//!   (`tests/aom_encode_backend.rs`). It is not a lossless *image* round trip:
//!   the RGB -> studio-range 4:2:0 conversion in front of it is lossy, and
//!   `EncoderConfig::lossless` is still refused by name here. History: at the
//!   pin before `45c53ddb` (zenavif#45) cq 0 hit a debug assertion in the
//!   port's leaf counter on flat content (`count_leaf` paraphrased libaom's
//!   `txb_split_count` predicate as a depth walk C never performs under
//!   `ONLY_4X4`); fixed at the root in zenav1-aom `21544fde`, and the canary
//!   that pinned the panic became the exactness gate above.
//! * speed 1..=10 -> `--cpu-used` 0..=9, linear ([`speed_to_cpu_used`]).
//!   The whole range is byte-gated.
//! * `--enable-cdef=0`, `--enable-restoration=1`: real aomenc's ALLINTRA
//!   defaults (`av1_cx_iface.c:3067`). All four combinations are gated
//!   upstream; this seam takes the defaults and does not expose the knobs.
//!
//! # Upstream parity, and where it stops
//!
//! At the pinned rev `encode_key_frame` is **186/186 cells byte-identical to
//! real aomenc** — mono / 4:2:0 / 4:2:2 / 4:4:4, bit depths 8/10/12,
//! 16x16..512x512, 20 crops including 1x1, all four CDEF x loop-restoration
//! combinations, `--cpu-used` 0..=9, and multi-tile up to four tiles — and its
//! streams decode to the same pixels under both real libaom and the in-repo
//! decoder (`crates/aom-encode/tests/self_contained_key_frame.rs`; re-run
//! 2026-09-02 here: 6/6 tests, 186/186 byte-exact, 20 decode cells).
//!
//! Three regions are pinned-divergent upstream rather than refused — the
//! streams are valid and decode, they just are not aomenc's bytes:
//! `--cpu-used >= 7` above roughly 3x3 superblocks, `--enable-cdef=1` at
//! `--cpu-used >= 4` (which this seam never selects), and a two-tile
//! 4160x64 cell at speeds >= 7. Byte-identity with aomenc is not something
//! this backend promises to zenavif callers in the first place; it is cited
//! because it is the evidence that the derived headers are right.
//!
//! # A third-party reader accepts the output (measured 2026-09-02)
//!
//! `tests/aom_encode_backend.rs` decodes with rav1d-safe, which is
//! independent of the aom port but still in-tree. Outside it entirely: a
//! 192x128 gradient encoded at quality 88 / speed 5 through this backend is
//! reported by `file(1)` as "ISO Media, AVIF Image", and macOS `sips` —
//! Apple's own AVIF decoder, sharing no code with this workspace — reads it
//! as 192x128 and transcodes it to PNG whose pixels match the source to
//! **mean 0.57 / max 3** per channel over 4608 sampled values.
//!
//! That number also confirms the range signalling from outside: the
//! top-left source pixel is (0, 0, 0), it codes to studio luma 16, and
//! Apple's decoder returns (1, 1, 1) — not (16, 16, 16), which is what a
//! decoder ignoring `color_range = 0` would give.
//!
//! **Re-measured 2026-09-03 across all three coded depths** (192x128
//! gradient, quality 88, speed 5; emitted by `dev/downstream-probe`'s `emit`
//! binary). `sips` reports the DEPTH as well as the dimensions, so this is
//! independent confirmation of the `av1C` `high_bitdepth` / `twelve_bit`
//! signalling by a decoder that shares no code with this workspace:
//!
//! | file | `sips` `bitsPerSample` | mean per-channel delta vs source | max |
//! |---|---|---|---|
//! | 8-bit | 8 | 0.919 | 5 |
//! | 10-bit | 10 | 0.690 | 3 |
//! | 12-bit | 12 | 0.674 | 4 |
//!
//! (73,728 8-bit channel values per file, after `sips` transcodes to PNG.
//! The high-bit-depth files score BETTER, which is the expected direction —
//! more coded precision on the same source — not evidence of anything else.)
//!
//! # Encode speed (MEASURED 2026-09-02 — `benchmarks/aom_backend_2026-09-02.*`)
//!
//! Against the zenravif backend on the same buffer, 4:2:0 8-bit, medians over
//! six qualities (Apple M4 Pro; harness `examples/aom_backend_bench.rs`):
//!
//! | size | aom s1 | zenravif s1 | aom s5 | zenravif s5 | aom s9 | zenravif s9 |
//! |---|---|---|---|---|---|---|
//! | 64² | 84 ms | 284 ms | 11 ms | 3.5 ms | 0.6 ms | 2.2 ms |
//! | 256² | 681 ms | 2425 ms | 102 ms | 36 ms | 3.9 ms | 29 ms |
//! | 512² | 2301 ms | 5847 ms | 256 ms | 119 ms | 13 ms | 109 ms |
//! | 1024² | 7855 ms | 24047 ms | 897 ms | 432 ms | 49 ms | 393 ms |
//!
//! **The speed ladders are misaligned** — the same shape of finding the
//! zenav1-svt seam records. aom is 2.5–3.2× faster at speed 1 and 3.9–8.0×
//! faster at speed 9, but 2.0–3.2× *slower* at speed 5. zenavif speed N does
//! not mean comparable work across backends.
//!
//! Per-pixel cost is **not** constant (ms/MP falls 7–25× from 64² to 1024²
//! for both backends), so no single ms/MP number is quoted and the
//! `alpha + beta·MP` fit is deliberately omitted — it is badly conditioned on
//! that grid. See the `.meta` for the per-size table and for why the
//! byte/quality columns are NOT an RD comparison.

use crate::Result;
use crate::encoder::{EncodeChromaSubsampling, EncodeColorModel, EncodePixelRange};
use crate::encoder::{EncodedImage, EncoderConfig, StillSignal, tight_plane};
use crate::error::Error;
use crate::yuv_convert::ForwardPixel;
use almost_enough::Stop;
use aom_encode::key_frame::{KeyFrameConfig, KeyFramePlanes};
use imgref::ImgRef;
use rgb::{Rgb, Rgba};
use whereat::at;

/// `AOM_USAGE_ALL_INTRA` — the only usage `encode_key_frame` gates.
const AOM_USAGE_ALL_INTRA: u32 = 2;

/// Map zenavif quality 1..=100 to aomenc `--cq-level` 63..=0.
///
/// Linear and endpoint-exact: quality 100 -> cq 0, quality 1 -> cq 63. Both
/// endpoints are byte-gated upstream (`cq0` / `cq63` sweep cells), so there is
/// no clamp away from either end (contrast [`crate::encoder_svt_rs::
/// quality_to_qp_gated`], which must avoid QP 0).
pub(crate) fn quality_to_cq_level(quality: f32) -> i32 {
    let q = quality.clamp(1.0, 100.0);
    // round((100 - q) * 63 / 99), so q=100 -> 0 and q=1 -> 63.
    let cq = ((100.0 - q) * 63.0 / 99.0).round() as i32;
    cq.clamp(0, 63)
}

/// The cq level one plane set codes at. Lossless pins cq 0 (coded-lossless);
/// AOM needs no zenravif feature for it, so every build honours the request.
fn coded_cq_level(config: &EncoderConfig, quality: f32) -> i32 {
    if config.lossless {
        0
    } else {
        quality_to_cq_level(quality)
    }
}

/// Map zenavif speed 1..=10 to aomenc `--cpu-used` 0..=9.
///
/// One-to-one: speed 1 (slowest/best) -> `--cpu-used 0`, speed 10 -> 9. The
/// whole range is byte-gated upstream, so unlike the zenav1-svt preset mapping
/// there is no remap or clamp hiding a distinction the encoder does not have.
pub(crate) fn speed_to_cpu_used(speed: u8) -> i32 {
    i32::from(speed.clamp(1, 10)) - 1
}

/// The RESOLVED encoder state an aom cell actually encodes with:
/// `(cpu_used, cq_level)`.
///
/// The aom half of the sweep planner's byte-identity contract
/// ([`crate::sweep::fingerprint`]). The planner's default mediators are
/// zenravif's (`quality_to_quantizer` + the `speed_derived` search table) and
/// this backend reads NEITHER — it resolves quality through
/// [`quality_to_cq_level`] and speed through [`speed_to_cpu_used`]. Hashing an
/// aom config with zenravif's mediators would both miss real aliases and risk
/// merging cells that differ, so the fingerprint routes here instead.
///
/// Both mappings are injective over their input ranges (speed 1..=10 is
/// one-to-one onto `--cpu-used` 0..=9; quality 1..=100 maps onto cq 63..=0 by
/// rounding, so adjacent qualities can alias — `(100 - q) * 63 / 99` steps by
/// 0.636 per quality point). Those aliases are exactly what a resolved-state
/// fingerprint is for.
pub(crate) fn aom_resolved_identity(config: &EncoderConfig) -> (u8, u8) {
    (
        speed_to_cpu_used(config.speed) as u8,
        coded_cq_level(config, config.quality) as u8,
    )
}

/// The configuration slice this seam implements. Everything else is refused by
/// name rather than silently served by zenravif or silently mis-encoded.
pub(crate) fn reject_unsupported_config(config: &EncoderConfig) -> Result<()> {
    if config
        .aom_tuning
        .superres
        .is_some_and(|n| !(9..=16).contains(&n))
    {
        return Err(at!(Error::InvalidParameters(
            "AOM superres denominator must be in 9..=16".into()
        )));
    }

    if config.lossless && config.aom_film_grain.is_some() {
        return Err(at!(Error::Unsupported(
            "source-lossless AOM cannot apply film-grain synthesis"
        )));
    }
    if config.aom_tuning.superres.is_some()
        && (config.lossless
            || quality_to_cq_level(config.quality) == 0
            || config.aom_tuning.tune != crate::AomTune::Psnr)
    {
        return Err(at!(Error::Unsupported(
            "AOM superres requires lossy PSNR tuning"
        )));
    }
    if config.color_model != EncodeColorModel::YCbCr {
        // Identity (GBR) is now SUPPORTED — at 4:4:4, which is where AV1
        // allows it. `matrix_coefficients = MC_IDENTITY` means the three
        // planes ARE G/B/R, so there is nothing to subsample; AV1 5.5.2 makes
        // `subsampling_x == subsampling_y == 0` a conformance requirement and
        // upstream's `validate_configuration` refuses the pairing. The old
        // blanket refusal ("identity/RGB has no defined 4:2:0 subsampling")
        // was right about 4:2:0 and wrong to conclude the model was
        // unsupported: it is the only way to encode MATHEMATICALLY lossless.
        if config.chroma_subsampling != EncodeChromaSubsampling::Yuv444 {
            return Err(at!(Error::Unsupported(
                "Av1Backend::Zenav1Aom: the RGB (identity) colour model requires \
                 4:4:4 — subsampling G/B/R planes is not defined in AV1. \
                 Use .chroma_subsampling(EncodeChromaSubsampling::Yuv444)"
            )));
        }
    }

    if config.lossless {
        // Lossless IS wired now — `--cq-level 0` is coded-lossless upstream
        // (base_qindex 0, Walsh-Hadamard), byte-identical to real aomenc
        // across 427 cells and asserted to reconstruct the CODED PLANES
        // exactly on 248/248 cells on both decoders.
        //
        // But "lossless" is a claim about the IMAGE, and everything in front
        // of the coded planes has to be lossless too. Refuse the combinations
        // that cannot be, rather than emit a smaller file and call it
        // lossless:
        if config.chroma_subsampling != EncodeChromaSubsampling::Yuv444 {
            return Err(at!(Error::Unsupported(
                "Av1Backend::Zenav1Aom: lossless requires 4:4:4 — 4:2:0 discards \
                 three quarters of the chroma before the encoder sees it. \
                 Use .chroma_subsampling(EncodeChromaSubsampling::Yuv444)"
            )));
        }
        if config.color_model != EncodeColorModel::Rgb {
            return Err(at!(Error::Unsupported(
                "Av1Backend::Zenav1Aom: mathematically lossless requires the RGB \
                 (identity/GBR) colour model — a YCbCr matrix round trip is not \
                 exactly invertible in integer samples. \
                 Use .color_model(EncodeColorModel::Rgb)"
            )));
        }
        if config.pixel_range == Some(EncodePixelRange::Limited) {
            return Err(at!(Error::Unsupported(
                "Av1Backend::Zenav1Aom: lossless requires full pixel range — the \
                 studio swing (16..235) cannot represent every input code point. \
                 Use .pixel_range(EncodePixelRange::Full)"
            )));
        }
    }
    Ok(())
}

/// The bit-depth envelope this seam accepts, shared by the encode path and
/// `EncoderConfig::validate` -- so a config that validates encodes and a
/// config that encodes validates. Returns the reason a `bit_depth`-bit encode
/// is refused, or `None` when it encodes.
///
/// 8, 10 and 12 all encode, for colour, alpha and grayscale (Cs400) alike --
/// all byte-gated upstream.
pub(crate) fn aom_depth_error(bit_depth: u8) -> Option<&'static str> {
    (!matches!(bit_depth, 8 | 10 | 12)).then_some(
        "Av1Backend::Zenav1Aom codes 8, 10 or 12 bits (aom_encode::key_frame gates \
         exactly those three); use EncodeBitDepth::Eight, ::Ten or ::Twelve",
    )
}

/// Build the `aom_encode` config for one still.
pub(crate) fn key_frame_config(
    config: &EncoderConfig,
    width: usize,
    height: usize,
    bit_depth: u8,
    monochrome: bool,
) -> KeyFrameConfig {
    let mut cfg = key_frame_config_with_tuning(
        config,
        width,
        height,
        bit_depth,
        monochrome,
        config.aom_tuning,
    );
    if let Some(table) = config
        .aom_film_grain
        .as_deref()
        .filter(|table| table.apply_grain)
    {
        let grain = cfg.film_grain.get_or_insert_with(Default::default);
        grain.apply_grain = true;
        grain.update_parameters = true;
        grain.random_seed = i32::from(table.random_seed);
        grain.num_y_points = i32::try_from(table.num_y_points).unwrap_or(i32::MAX);
        grain.num_cb_points = i32::try_from(table.num_cb_points).unwrap_or(i32::MAX);
        grain.num_cr_points = i32::try_from(table.num_cr_points).unwrap_or(i32::MAX);
        grain.scaling_points_y = table.scaling_points_y.map(|pt| pt.map(i32::from));
        grain.scaling_points_cb = table.scaling_points_cb.map(|pt| pt.map(i32::from));
        grain.scaling_points_cr = table.scaling_points_cr.map(|pt| pt.map(i32::from));
        grain.chroma_scaling_from_luma = table.chroma_scaling_from_luma;
        grain.scaling_shift = i32::from(table.scaling_shift);
        grain.ar_coeff_lag = i32::from(table.ar_coeff_lag);
        grain.ar_coeffs_y = table.ar_coeffs_y.map(i32::from);
        grain.ar_coeffs_cb = table.ar_coeffs_cb.map(i32::from);
        grain.ar_coeffs_cr = table.ar_coeffs_cr.map(i32::from);
        grain.ar_coeff_shift = i32::from(table.ar_coeff_shift);
        grain.grain_scale_shift = i32::from(table.grain_scale_shift);
        grain.cb_mult = i32::from(table.cb_mult);
        grain.cb_luma_mult = i32::from(table.cb_luma_mult);
        grain.cb_offset = i32::from(table.cb_offset);
        grain.cr_mult = i32::from(table.cr_mult);
        grain.cr_luma_mult = i32::from(table.cr_luma_mult);
        grain.cr_offset = i32::from(table.cr_offset);
        grain.overlap_flag = table.overlap_flag;
        grain.clip_to_restricted_range = table.clip_to_restricted_range;
    }
    cfg
}

pub(crate) fn validate_still_controls(
    config: &EncoderConfig,
    width: usize,
    height: usize,
    bit_depth: u8,
    monochrome: bool,
) -> core::result::Result<(), String> {
    reject_unsupported_config(config).map_err(|e| e.to_string())?;
    let cfg = key_frame_config(config, width, height, bit_depth, monochrome);
    cfg.validate_configuration().map_err(|e| e.to_string())?;
    if let Some(grain) = cfg.film_grain {
        let has_chroma_points = grain.num_cb_points != 0 || grain.num_cr_points != 0;
        if (monochrome && (has_chroma_points || grain.chroma_scaling_from_luma))
            || (has_chroma_points
                && (grain.chroma_scaling_from_luma
                    || (cfg.ss_x == 1 && cfg.ss_y == 1 && grain.num_y_points == 0)))
            || (cfg.ss_x == 1
                && cfg.ss_y == 1
                && ((grain.num_cb_points == 0) != (grain.num_cr_points == 0)))
        {
            return Err("film grain chroma scaling does not match the coded chroma format".into());
        }
        for points in [
            &grain.scaling_points_y[..grain.num_y_points as usize],
            &grain.scaling_points_cb[..grain.num_cb_points as usize],
            &grain.scaling_points_cr[..grain.num_cr_points as usize],
        ] {
            if points.windows(2).any(|w| w[0][0] >= w[1][0]) {
                return Err("film grain scaling-point intensities must strictly increase".into());
            }
        }
    }
    Ok(())
}

fn key_frame_config_with_tuning(
    config: &EncoderConfig,
    width: usize,
    height: usize,
    bit_depth: u8,
    monochrome: bool,
    tuning: crate::AomStillTuning,
) -> KeyFrameConfig {
    use crate::{AomScreenTrial, AomTune};
    use aom_encode::key_frame::{KeyFrameMode, Tune};

    // Monochrome carries (1, 1) — the AOM_IMG_FMT_I420 a mono image allocates;
    // `encode_key_frame` rejects any other ss for mono. Colour honours the
    // caller's request, whose DEFAULT is 4:4:4.
    let (ss_x, ss_y) = if monochrome {
        (1, 1)
    } else {
        match config.chroma_subsampling {
            EncodeChromaSubsampling::Yuv444 => (0, 0),
            EncodeChromaSubsampling::Yuv420 => (1, 1),
            EncodeChromaSubsampling::Yuv422 => (1, 0),
        }
    };
    // The upstream constructor is non-exhaustive; preserve this seam's
    // pre-cancellation tool settings explicitly below.
    let mut cfg = KeyFrameConfig::allintra_speed0(
        width,
        height,
        bit_depth,
        monochrome,
        ss_x,
        ss_y,
        // `lossless` pins cq 0 — coded-lossless upstream (base_qindex 0), which
        // reconstructs the coded planes EXACTLY. `reject_unsupported_config` has
        // already refused every combination in front of it that would make the
        // IMAGE lossy anyway (subsampling, a YCbCr matrix, studio range).
        coded_cq_level(config, config.quality),
    );
    cfg.cpu_used = speed_to_cpu_used(config.speed);
    cfg.usage = AOM_USAGE_ALL_INTRA;
    // Real aomenc's ALLINTRA defaults (`av1_cx_iface.c:3067`): CDEF off
    // ("CDEF has been found to blur images"), loop restoration on. Both
    // are byte-gated upstream at every speed in this combination.
    cfg.enable_cdef = false;
    cfg.enable_restoration = !config.aom_disable_restoration.unwrap_or(false);
    cfg.enable_palette = tuning.palette;
    cfg.enable_intrabc = tuning.intrabc;
    cfg.apply_tune(match tuning.tune {
        AomTune::Psnr => Tune::Psnr,
        AomTune::Iq => Tune::Iq,
        AomTune::Ssimulacra2 => Tune::Ssimulacra2,
    });
    cfg.enable_cdef &= !config.aom_disable_cdef;
    cfg.quality.cdef_adaptive &= cfg.enable_cdef;
    if tuning.effective_screen_trial() != AomScreenTrial::Off {
        cfg.mode = KeyFrameMode::Zenaom;
        if tuning.screen_trial == AomScreenTrial::Nominated {
            cfg.screen_likelihood = Some(1.0);
        }
    }
    if let Some(px) = tuning.max_partition {
        cfg.tools.max_partition_size_px = u32::from(px);
    }
    if let Some(denom) = tuning.superres {
        cfg.superres_denom = denom;
        cfg.enable_restoration = false;
    }
    // The CICP description + range. `full_range` is now CONFIGURATION
    // upstream (`ColorDescription`), so a full-range still is codable
    // instead of refused; the CICP triple stays "unspecified" because the
    // `colr` box carries the colorimetry for this seam (see the module
    // docs) and signalling it twice invites the two to disagree.
    cfg.color = {
        let mut c = aom_encode::key_frame::ColorDescription::default();
        c.full_range = wants_full_range(config);
        // MC_IDENTITY (0) for the GBR path, "unspecified" otherwise. The
        // primaries/transfer stay unspecified either way: the `colr` box
        // carries the colorimetry for this seam, and signalling it in two
        // places invites the two to disagree.
        c.matrix_coefficients = if !monochrome && wants_identity(config) {
            0
        } else {
            2
        };
        c
    };
    cfg
}

/// Whether this encode signals FULL pixel range.
///
/// `EncodePixelRange::Full` used to be refused here, citing the upstream
/// sequence header's pinned `color_range = 0`. That pin is gone
/// (`ColorDescription`), so the request is honoured: the samples are converted
/// with the full-range recipe AND the sequence header says so, which are the
/// two halves that have to agree.
pub(crate) fn wants_full_range(config: &EncoderConfig) -> bool {
    // Identity (GBR) planes ARE the source samples; coding them against the
    // studio swing would quantize them, so identity always carries full range.
    // Lossless implies identity (see `reject_unsupported_config`), hence full range
    // too.
    wants_identity(config) || matches!(config.pixel_range, Some(EncodePixelRange::Full))
}

/// Whether this encode uses the identity (GBR) "matrix" — i.e. no colour
/// conversion at all, the AV1 `MC_IDENTITY` path. Only legal at 4:4:4.
fn wants_identity(config: &EncoderConfig) -> bool {
    config.color_model == EncodeColorModel::Rgb
}

/// The forward-conversion range that matches [`wants_full_range`].
fn fwd_range(config: &EncoderConfig) -> crate::yuv_convert::YuvRange {
    if wants_full_range(config) {
        crate::yuv_convert::YuvRange::Full
    } else {
        crate::yuv_convert::YuvRange::Limited
    }
}

/// Run one `encode_key_frame` and translate its refusals into `Error`.
/// `stop` is polled once per superblock inside the AOM encode (and per SB row
/// of the phase-2 repack); a fired token surfaces as a cancelled `Error`
/// rather than a truncated payload.
fn encode_key_frame_checked(
    planes: KeyFramePlanes<'_>,
    cfg: &KeyFrameConfig,
    stop: &almost_enough::StopToken,
    pulse: Option<&dyn zencodec::Pulse>,
) -> Result<Vec<u8>> {
    let mut opts = aom_encode::key_frame::EncodeConfig::new().with_stop(stop);
    if let Some(pulse) = pulse {
        opts = opts.with_pulse(pulse);
    }
    aom_encode::key_frame::encode_key_frame_with(planes, cfg, &opts).map_err(|e| match e {
        aom_encode::key_frame::KeyFrameError::Cancelled(r) => at!(Error::from(r)),
        e => at!(Error::Encode(format!("zenav1-aom key-frame encode: {e}"))),
    })
}

/// Mux the coded items into an AVIF file. Everything the container says about
/// the payload comes from `cfg`, the configuration that payload was coded with,
/// so the two cannot disagree.
fn mux_aom(
    config: &EncoderConfig,
    cfg: &KeyFrameConfig,
    payload: Vec<u8>,
    alpha: Option<Vec<u8>>,
) -> Result<EncodedImage> {
    let (width, height) = crate::encoder::container_dims(cfg.width, cfg.height)?;
    let (color_primaries, transfer_characteristics) = crate::encoder::color_cicp(config);
    let aviffy = crate::encoder::still_container(
        config,
        StillSignal {
            seq_profile: u8::try_from(cfg.profile()).unwrap_or(0),
            // Mono codes ss (1, 1), the I420 layout a mono image allocates;
            // `monochrome` is what actually suppresses chroma.
            chroma_subsampling: (cfg.ss_x == 1, cfg.ss_y == 1),
            monochrome: cfg.monochrome,
            full_range: cfg.color.full_range,
            color_primaries,
            transfer_characteristics,
            has_alpha: alpha.is_some(),
        },
    )?;
    // The serializer derives the `av1C` depth flags and `pixi` from this.
    let avif_file = aviffy
        .try_to_vec(&payload, alpha.as_deref(), width, height, cfg.bit_depth)
        .map_err(|e| crate::encoder::map_encode_error(e, "AVIF serialization failed"))?;
    Ok(EncodedImage {
        avif_file,
        color_byte_size: payload.len(),
        alpha_byte_size: alpha.as_ref().map_or(0, Vec::len),
    })
}

/// An input sample type of this adapter's RGB, RGBA and grayscale entries.
pub(crate) trait AomSample: Copy {
    const IS_16BIT: bool;
    /// This full-range sample as a code at `bit_depth`. Scaled, not widened:
    /// the input maximum must reach the coded maximum, or white, opaque alpha
    /// and lossless round trips all break.
    fn to_depth(self, bit_depth: u8) -> u16;
    /// This colour sample multiplied by `alpha`.
    fn associate(self, alpha: Self) -> Self;
}

impl AomSample for u8 {
    const IS_16BIT: bool = false;
    fn to_depth(self, bit_depth: u8) -> u16 {
        let code = u16::from(self);
        let shift = bit_depth - 8;
        (code << shift) | (code >> (8 - shift))
    }
    fn associate(self, alpha: Self) -> Self {
        crate::encoder::associate_u8(self, alpha)
    }
}

impl AomSample for u16 {
    const IS_16BIT: bool = true;
    /// Nearest code, the rule every other backend and the decoder's widening
    /// invert: a lossless identity encode decodes bit-identically across
    /// backends.
    fn to_depth(self, bit_depth: u8) -> u16 {
        crate::convert::scale_from_u16(self, bit_depth)
    }
    fn associate(self, alpha: Self) -> Self {
        crate::encoder::associate_u16(self, alpha)
    }
}

/// The colour planes this seam feeds `encode_key_frame`, as tight `u16`
/// samples at the depth, subsampling and range `cfg` signals.
///
/// Identity planes ARE the source channels in AV1's G/B/R order, with no matrix
/// and no range compression; `codes` scales one pixel to the coded depth. This
/// is the only path on which the image, not merely the coded planes, can be
/// lossless.
fn color_planes<P: ForwardPixel>(
    img: ImgRef<'_, P>,
    cfg: &KeyFrameConfig,
    config: &EncoderConfig,
    codes: impl Fn(P) -> Rgb<u16>,
) -> [Vec<u16>; 3] {
    use crate::yuv_convert::*;
    let (width, height) = (cfg.width, cfg.height);
    let chroma_len = width.div_ceil(1 << cfg.ss_x) * height.div_ceil(1 << cfg.ss_y);
    let mut y = vec![0u16; width * height];
    let mut u = vec![0u16; chroma_len];
    let mut v = vec![0u16; chroma_len];
    if wants_identity(config) {
        debug_assert_eq!(
            (cfg.ss_x, cfg.ss_y),
            (0, 0),
            "MC_IDENTITY is 4:4:4 only (AV1 5.5.2)"
        );
        for (i, pixel) in img.pixels().enumerate() {
            let code = codes(pixel);
            y[i] = code.g;
            u[i] = code.b;
            v[i] = code.r;
        }
        return [y, u, v];
    }
    let convert = match (cfg.ss_x, cfg.ss_y) {
        (1, 1) => rgbx_to_yuv420_u16::<P>,
        (1, 0) => rgbx_to_yuv422_u16::<P>,
        _ => rgbx_to_yuv444_u16::<P>,
    };
    convert(
        img.buf(),
        img.stride(),
        width,
        height,
        cfg.bit_depth,
        fwd_range(config),
        YuvMatrix::Bt601,
        &mut y,
        &mut u,
        &mut v,
    );
    [y, u, v]
}

/// Shared tail of every entry point: code the colour (or monochrome) item, the
/// alpha item when there is one, and mux.
fn encode_still(
    planes: KeyFramePlanes<'_>,
    alpha: Option<&[u16]>,
    cfg: &KeyFrameConfig,
    config: &EncoderConfig,
    stop: &almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    stop.check().map_err(|e| at!(Error::from(e)))?;
    let payload = encode_key_frame_checked(
        planes,
        cfg,
        stop,
        pulse.map(zencodec::SharedPulse::as_pulse),
    )?;
    stop.check().map_err(|e| at!(Error::from(e)))?;
    let alpha_payload = match alpha {
        Some(alpha) => {
            let payload = encode_alpha_plane(alpha, cfg, config, stop)?;
            stop.check().map_err(|e| at!(Error::from(e)))?;
            Some(payload)
        }
        None => None,
    };
    mux_aom(config, cfg, payload, alpha_payload)
}

pub(crate) fn premultiplied_alpha_error(config: &EncoderConfig) -> Option<&'static str> {
    (config.lossless && config.alpha_color_mode == crate::EncodeAlphaMode::Premultiplied)
        .then_some("source-lossless AOM RGBA requires unassociated alpha")
}

/// Encode the alpha plane as the Cs400 monochrome
/// auxiliary item an AVIF `auxl` alpha reference points at.
///
/// # Why this is a separate encode
///
/// AVIF codes alpha as its OWN AV1 image item — a monochrome stream with the
/// same dimensions as the colour item — not as a fourth plane. The mono encode
/// it needs has existed at this seam since the gray8 path landed; what was
/// missing was the item, which is why `encode_rgba8` / `encode_rgba16` used to
/// land in `reject_aom_backend`.
///
/// **Alpha is FULL RANGE.** An alpha sample is a coverage fraction: 0 means
/// none and the maximum means complete, so the studio swing would both clip
/// and quantize it. That is exactly what the upstream sequence header's pinned
/// `color_range = 0` made impossible, and why this could not be wired before
/// `ColorDescription` existed.
fn encode_alpha_plane(
    alpha: &[u16],
    color: &KeyFrameConfig,
    config: &EncoderConfig,
    stop: &almost_enough::StopToken,
) -> Result<Vec<u8>> {
    let mut cfg = key_frame_config_with_tuning(
        config,
        color.width,
        color.height,
        color.bit_depth,
        true,
        crate::AomStillTuning::default(),
    );
    cfg.cq_level = coded_cq_level(config, crate::encoder::effective_alpha_quality(config));
    cfg.color = {
        let mut c = aom_encode::key_frame::ColorDescription::default();
        c.full_range = true;
        c
    };
    // A mono encode reads only the luma plane; `encode_key_frame` still wants
    // the chroma slices to exist and be empty for monochrome.
    encode_key_frame_checked(KeyFramePlanes::new(alpha, &[], &[]), &cfg, stop, None)
}

/// Refuse what this adapter cannot code before anything allocates, and resolve
/// the depth to code at.
///
/// The depth comes from the one shared resolver,
/// [`EncoderConfig::coded_bit_depth_bits`]: 8 (the default for 8-bit input),
/// 10 (the default for 16-bit input) and 12 all encode.
fn admit(
    config: &EncoderConfig,
    (width, height): (usize, usize),
    input_is_16bit: bool,
    has_alpha: bool,
    stop: &almost_enough::StopToken,
) -> Result<u8> {
    stop.check().map_err(|e| at!(Error::from(e)))?;
    reject_unsupported_config(config)?;
    if has_alpha && let Some(reason) = premultiplied_alpha_error(config) {
        return Err(at!(Error::Unsupported(reason)));
    }
    let bit_depth = config.coded_bit_depth_bits(input_is_16bit);
    if let Some(reason) = aom_depth_error(bit_depth) {
        return Err(at!(Error::Unsupported(reason)));
    }
    if width == 0 || height == 0 {
        return Err(at!(Error::Encode(
            "Av1Backend::Zenav1Aom: width and height must be non-zero".into()
        )));
    }
    Ok(bit_depth)
}

/// Encode an RGB image to AVIF via the zenav1-aom backend.
///
/// **KEY-frame / still scope only** — see the module docs. Cancellation is
/// checked at the seam's phase boundaries and once per superblock inside the
/// encode.
///
/// The conversion quantizes at the OUTPUT depth, so an 8-bit source coded at 10
/// or 12 bits gains chroma-average precision it would lose through an 8-bit
/// quantize-then-widen — it does not gain luma detail it never had.
pub(crate) fn encode_rgb<S: AomSample>(
    img: ImgRef<'_, Rgb<S>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage>
where
    Rgb<S>: ForwardPixel,
{
    let (width, height) = (img.width(), img.height());
    let depth = admit(config, (width, height), S::IS_16BIT, false, &stop)?;
    stop.check().map_err(|e| at!(Error::from(e)))?;
    let cfg = key_frame_config(config, width, height, depth, false);
    let [y, u, v] = color_planes(img, &cfg, config, |p| {
        Rgb::new(
            p.r.to_depth(depth),
            p.g.to_depth(depth),
            p.b.to_depth(depth),
        )
    });
    let planes = KeyFramePlanes::new(&y, &u, &v);
    encode_still(planes, None, &cfg, config, &stop, pulse)
}

/// Encode an RGBA image to AVIF via the zenav1-aom backend: a colour item plus
/// a Cs400 alpha auxiliary item.
pub(crate) fn encode_rgba<S: AomSample>(
    img: ImgRef<'_, Rgba<S>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage>
where
    Rgba<S>: ForwardPixel,
{
    let (width, height) = (img.width(), img.height());
    let depth = admit(config, (width, height), S::IS_16BIT, true, &stop)?;
    let alpha = tight_plane(img, &stop, |p| p.a.to_depth(depth))?;
    let associated =
        crate::encoder::associated_color(img, config.alpha_color_mode, &stop, S::associate)?;
    let color = associated
        .as_deref()
        .map_or(img, |pixels| ImgRef::new(pixels, width, height));
    stop.check().map_err(|e| at!(Error::from(e)))?;
    let cfg = key_frame_config(config, width, height, depth, false);
    let [y, u, v] = color_planes(color, &cfg, config, |p| {
        Rgb::new(
            p.r.to_depth(depth),
            p.g.to_depth(depth),
            p.b.to_depth(depth),
        )
    });
    let planes = KeyFramePlanes::new(&y, &u, &v);
    encode_still(planes, Some(&alpha), &cfg, config, &stop, pulse)
}

/// Encode an 8-bit grayscale image to AVIF as true monochrome (Cs400) via the
/// zenav1-aom backend.
#[cfg(feature = "encode-mono")]
pub(crate) fn encode_gray8(
    img: ImgRef<'_, u8>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let (width, height) = (img.width(), img.height());
    let bit_depth = admit(config, (width, height), false, false, &stop)?;

    // Gray8 samples have the same FULL-range pixel semantics as RGB8, so the
    // conversion has to answer two questions the old one answered by hardcode:
    // which range the stream signals, and at what depth.
    //
    // This was a live mis-signalling bug for exactly as long as full range was
    // reachable at this seam. Before that landing `pixel_range(Full)` was
    // refused, so mapping unconditionally to studio 16..235 was always right;
    // afterwards a caller asking for full range got a header saying `full_range
    // = true` over studio-mapped samples — measured as coded luma 16..232 for a
    // 0..252 source, i.e. a washed-out image on any decoder that honours the
    // header. `the_gray_path_codes_the_range_it_signals` is the gate.
    let shift = bit_depth - 8;
    let full_range = wants_full_range(config);
    let y = tight_plane(img, &stop, |s: u8| {
        if full_range {
            s.to_depth(bit_depth)
        } else {
            // Studio swing at the coded depth: 16..235 scaled by 1 << shift.
            //
            // In u32 deliberately: at 12 bits the numerator reaches
            // 255 * (219 << 4) = 893,520, which WRAPS in u16 and produced a
            // non-monotonic ramp (measured: a 10-bit luma max of 319 where
            // the arithmetic calls for 930). The values fit u16 again only
            // after the divide.
            let scaled = (u32::from(s) * (219u32 << shift) + 127) / 255;
            (16 << shift) + u16::try_from(scaled).unwrap_or(u16::MAX)
        }
    })?;

    encode_gray_codes(&y, width, height, bit_depth, config, &stop, pulse)
}

#[cfg(feature = "encode-mono")]
pub(crate) fn encode_gray_codes(
    y: &[u16],
    width: usize,
    height: usize,
    bit_depth: u8,
    config: &EncoderConfig,
    stop: &almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let cfg = key_frame_config(config, width, height, bit_depth, true);
    let planes = KeyFramePlanes::new(y, &[], &[]);
    encode_still(planes, None, &cfg, config, stop, pulse)
}

#[cfg(test)]
mod cancellation_config_tests {
    #[test]
    fn cancellation_update_preserves_screen_search_defaults() {
        let config = crate::EncoderConfig::new();
        for speed in [0, 5, 10] {
            let config = config.clone().speed(speed);
            let cfg = super::key_frame_config(&config, 64, 64, 8, false);
            assert!(!cfg.enable_palette);
            assert!(!cfg.enable_intrabc);
        }
    }
}
