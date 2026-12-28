# <img src="https://raw.githubusercontent.com/imazen/zenavif/main/assets/icon.svg" width="32" height="32" align="absmiddle" alt=""> zenavif

<!-- crates.io:skip-start -->
[![crates.io](https://img.shields.io/crates/v/zenavif?style=flat-square)](https://crates.io/crates/zenavif)
[![docs.rs](https://img.shields.io/docsrs/zenavif/latest?style=flat-square)](https://docs.rs/zenavif/latest/zenavif/)
[![MSRV](https://img.shields.io/badge/MSRV-1.93-52525b?style=flat-square)](https://github.com/imazen/zenavif/blob/main/Cargo.toml)
[![fuzzing](https://img.shields.io/badge/fuzzing-continuous-0f766e?style=flat-square)](#license--support)
[![crates.io downloads](https://img.shields.io/crates/d/zenavif?style=flat-square)](https://crates.io/crates/zenavif)
<!-- crates.io:skip-end -->

<a href="#license--support">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.imazen.io/badges/zenavif-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.imazen.io/badges/zenavif-light.svg">
    <img alt="Imazen-Supported zenavif spec plate" src="https://www.imazen.io/badges/zenavif.svg">
  </picture>
</a>

AVIF image decoding and encoding in Rust, built on [rav1d-safe](https://github.com/imazen/rav1d-safe) and [zenavif-parse](https://crates.io/crates/zenavif-parse). Supports 8/10/12-bit color, alpha, HDR metadata, gain maps, and animated sequences.

## Quick start

```toml
[dependencies]
zenavif = "0.2.0"               # decode only (pure-Rust, safe)
# zenavif = { version = "0.2.0", features = ["encode"] }   # add AVIF encoding
```

`decode` returns a [`PixelBuffer`](https://docs.rs/zenpixels) (re-exported as
`zenavif::PixelBuffer`). It carries width, height, stride, bit depth, and color
metadata — it is **not** a flat `Vec<u8>`. See *Getting RGBA8 pixels* below to
get bytes.

```rust
use zenavif::decode;

let avif_data = std::fs::read("image.avif").unwrap();
let image = decode(&avif_data).unwrap();
println!("{}x{}", image.width(), image.height());
```

## What it does

- Decodes 8/10/12-bit AVIF with all chroma subsampling modes (4:2:0, 4:2:2, 4:4:4, monochrome)
- Handles alpha channels (straight and premultiplied)
- Supports full and limited color range, HDR color spaces (BT.2020, P3, etc.)
- Preserves EXIF, XMP, rotation, mirror, clean aperture, pixel aspect ratio, HDR metadata
- Decodes animated AVIF sequences with per-frame timing
- Decodes gain maps (ISO 21496-1) and depth auxiliary images from AVIF containers
- Encodes AVIF with optional gain map embedding via `GainMapConfig` (requires `encode` feature)
- Encodes AVIF with [zenravif](https://lib.rs/crates/zenravif) or the pure-Rust SVT-AV1 port [zenav1-svt](https://github.com/imazen/zenav1-svt) (optional `encode` feature)
- `#![forbid(unsafe_code)]` by default in `zenavif`, `zenavif-parse`, and `zenavif-serialize`, with pure-Rust defaults across the AV1 codec backends (transitive dependencies may still use `unsafe`; assembly / C FFI paths remain opt-in behind `unsafe-asm` and `encode-asm`).
- Cooperative cancellation and progress reporting via the [`enough`](https://crates.io/crates/enough) and [`how-far`](https://crates.io/crates/how-far) crates (`zencodec` `Pulse` / `SharedPulse`)

Container inventory is opt-in with `inventory`; see the [metadata integration report](docs/METADATA_INTEGRATION.md) for the feature boundary and validation.

### Getting RGBA8 pixels

To pull tightly-packed 8-bit RGBA bytes out of the decoded buffer (regardless of
the source's channel order, subsampling, or bit depth), normalize with
[`zenpixels-convert`](https://crates.io/crates/zenpixels-convert):

```toml
# Cargo.toml — add alongside zenavif
zenpixels-convert = { version = "0.6", features = ["rgb"] }
```

```rust
use zenavif::decode;
use zenpixels_convert::PixelBufferConvertTypedExt; // brings to_rgba8() into scope

let image = decode(&avif_data).unwrap();
let rgba = image.to_rgba8();                  // PixelBuffer<Rgba<u8>>, always 8-bit RGBA
let (w, h) = (rgba.width(), rgba.height());
let bytes: Vec<u8> = rgba.copy_to_contiguous_bytes(); // w * h * 4, no row padding
```

`to_rgb8()`, `to_gray8()`, and `to_bgra8()` are also available. If you instead
want to keep the buffer as `imgref` rows for re-encoding, add the `imgref`
feature and use `try_as_imgref::<rgb::Rgba<u8>>()` (returns `None` unless the
buffer is exactly RGBA8 — `to_rgba8()` is the conversion that never fails).

> **Bit depth:** the decoder outputs the AV1 bitstream's native depth, so a
> 10-bit file yields a **16-bit** `PixelBuffer`. `to_rgba8()` downscales to 8-bit
> for you; if you want the decoder itself to emit 8-bit, set
> `DecoderConfig::new().prefer_8bit(true)` (see *Decoder output depth*).

### Custom configuration

```rust
use zenavif::{decode_with, DecoderConfig};
use enough::Unstoppable;

let config = DecoderConfig::new()
    .threads(4)
    .apply_grain(true)
    .frame_size_limit(8192 * 8192); // tighten the 120 MP default — see note below

let avif_data = std::fs::read("image.avif").unwrap();
let image = decode_with(&avif_data, &config, &Unstoppable).unwrap();
```

> **Server safety — `frame_size_limit` defaults to 120 MP (`120_000_000`).** The
> bare `decode()` entry point and a default `DecoderConfig` enforce this cap
> pre-flight, before any frame allocation, so an out-of-range frame fails fast
> instead of forcing a large allocation. 120 MP admits ~108 MP phone photos
> (`12000 * 9000`) while still bounding untrusted input by default. To tighten,
> pass `.frame_size_limit(max_w * max_h)` sized to what your service accepts
> (e.g. `8192 * 8192` ≈ 67 MP); to opt out entirely, pass
> `.frame_size_limit(0)` (unbounded).

### Errors and cancellation

`decode*`/`encode*` return `Result<_, whereat::At<Error>>`. The
[`At`](https://docs.rs/whereat) wrapper records the source location for
server-side logs — read it with `.location()` (returns `Option<&Location>`, with
`file()`/`line()`); call `.error()` (borrow) or `.decompose().0` (owned) to get
the inner `Error` enum to match on, and map it to an HTTP status — malformed input
(`Error::Parse`, `Error::Decode`, `ValidationError`) is a client `4xx`, while a
resource trip from your `frame_size_limit` should be a `413`/`422`.

Cancellation differs by direction, by design:

- **Decode** takes `&(impl enough::Stop)` — pass `&enough::Unstoppable` for no
  cancellation, or a real, thread-safe stopper from the
  [`almost-enough`](https://crates.io/crates/almost-enough) crate (`cargo add
  almost-enough`): `let stop = almost_enough::Stopper::new();`, then
  `decode_with(bytes, &config, &stop)?`, and call `stop.cancel()` (it is `Clone`)
  from a deadline/disconnect watcher thread.
- **Encode** takes an `almost_enough::StopToken` (the encoder's backend uses the
  `almost_enough` crate) — build one with `StopToken::new(enough::Unstoppable)`
  for the no-op case, as the encode examples below show.
- **zencodec `Pulse` & video sessions** — `AvifDecodeJob` / `AvifEncodeJob`, the
  animation decoders, and AV1 video sessions (`Av1VideoDecoder::with_pulse`,
  `Av1VideoEncoder::with_pulse` behind `media` / `media-encode`) forward
  cooperative progress and cancellation into `rav1d-safe`, `zenrav1e`,
  `zenav1-svt`, and `zenav1-aom`. Native decode cancellation preserves the
  triggered `enough::StopReason` (`Cancelled`, `TimedOut`, etc.).

### Animation

```rust
let avif_data = std::fs::read("animation.avif").unwrap();
let animation = zenavif::decode_animation(&avif_data).unwrap();
for frame in &animation.frames {
    println!("{}x{} frame, {}ms",
        frame.pixels.width(), frame.pixels.height(), frame.duration_ms);
}
```

### Encoding (requires `encode` feature)

```rust,ignore
use zenavif::{encode, decode};

let image = decode(&std::fs::read("input.avif").unwrap()).unwrap();
let encoded = zenavif::encode(&image).unwrap();
std::fs::write("output.avif", &encoded.avif_file).unwrap();
```

### Encoding with custom config

```rust,ignore
use zenavif::{EncoderConfig, encode_with, decode, Unstoppable};
use almost_enough::StopToken;

let image = decode(&std::fs::read("input.avif").unwrap()).unwrap();

let config = EncoderConfig::new()
    .quality(80.0)   // 1.0 (worst) to 100.0 (best)
    .speed(4);       // 1 (slowest) to 10 (fastest)

// StopToken::new(Unstoppable) is the no-op token; pass a real stopper to cancel.
let encoded = encode_with(&image, &config, StopToken::new(Unstoppable)).unwrap();
std::fs::write("output.avif", &encoded.avif_file).unwrap();
```

### Choosing and tuning the encoder backend

`encode` builds two AV1 encoders. **zenav1-svt** (`Av1Backend::Zenav1Svt`)
supports 8/10/12-bit stills, alpha and grayscale. It encodes 4:2:0 and 4:4:4
animation at 8 or 10 bits. For lossless RGB/RGBA, use full-range 4:4:4 RGB
identity with unassociated alpha. **zenravif** (`Av1Backend::Zenravif`) covers
8/10/12-bit color, 4:4:4 animation and the `encode-imazen` controls below.

Until you call `.backend(..)`, the backend is chosen per request: zenav1-svt
when it can code the request, otherwise zenav1-aom (with `zenav1-aom-encode`),
otherwise zenravif. The choice is made before any encoding and is part of the
encode's identity (fingerprints and replayed routes record the backend that
ran). SVT-only settings such as `with_svt_tuning` keep a request on zenav1-svt.
Once you call `.backend(..)` the backend is a contract: a request it cannot
code is an error, never silently served by another one. Pin
`.backend(Av1Backend::Zenravif)` to keep the bytes earlier releases produced.

```rust,ignore
use zenavif::{Av1Backend, EncoderConfig, SvtTune, SvtTuning};

// SVT's still-image recipe (tune IQ: QM, variance boost, sharpness 7).
let still = EncoderConfig::new()
    .backend(Av1Backend::Zenav1Svt)
    .quality(80.0)
    .with_svt_tuning(SvtTuning::still_image());

// Or pick individual SVT controls.
let custom = EncoderConfig::new().backend(Av1Backend::Zenav1Svt).with_svt_tuning(
    SvtTuning::new().tune(SvtTune::Ssim).sharpness(4).variance_boost(Some(3)),
);
```

`encode_with` takes a decoded `&PixelBuffer`. If you have raw pixels in hand,
use `encode_rgb8` / `encode_rgba8` / `encode_rgb16` / `encode_rgba16`, which take
an `imgref::ImgRef` of the matching `rgb` pixel type (e.g.
`encode_rgb8(img, &config, StopToken::new(Unstoppable))`).

## Encoder configuration guide

With `encode`, automatic routing prefers **zenav1-svt** when eligible (tuned via `SvtTuning` and mapped onto SVT presets), falling back to **zenav1-aom** (with `zenav1-aom-encode`) and **zenravif**; the measurements and tuning knobs below cover the **zenravif** backend (`.backend(Av1Backend::Zenravif)`).

### Speed vs quality tradeoffs

Speed controls how much time the encoder spends optimizing. Higher speeds
produce slightly larger files but encode much faster. Quality is comparable
across speeds — the main tradeoff is encode time vs file size, not visual quality.

<!-- crates.io:skip-start -->
Measured on a 512×512 photographic image (CID22 corpus), q80, 8-bit
([full sweep data](benchmarks/avif_encode_fine_sweep_2026-04-16.tsv) ·
[methodology](benchmarks/README.md)):

| Speed | Encode time | File size | Compression ratio | zensim |
|------:|:----------:|:---------:|:-----------------:|:------:|
| 1 | 1.1s | 55.9K | 14.1x | 85.4 |
| 2 | 1.1s | 55.9K | 14.1x | 85.4 |
| 4 | 0.8s | 56.5K | 13.9x | 85.5 |
| 6 | 0.2s | 56.8K | 13.8x | 85.5 |
| 10 | 78ms | 59.0K | 13.3x | 85.4 |
<!-- crates.io:skip-end -->

Speed 4 is a good default. Speed 6 gives 4x faster encoding with identical quality.
Speed 10 is best for real-time/interactive use — still good quality at ~80ms per frame.
Speed 1-2 produce marginally smaller files but take 5-14x longer than speed 4.

### Quality parameter

The `quality` parameter maps to an AV1 quantizer index. The default is **75**
(high quality); the reference points below bracket the useful range:

| Quality | Use case | Typical compression |
|--------:|----------|:-------------------:|
| 30 | Thumbnails, previews | 100-120x |
| 50 | Web images (aggressive) | 40-45x |
| 65 | Web images (balanced) | 22-25x |
| 80 | High quality | 12-14x |
| 95 | Near-lossless | 5-6x |
| 100 | Lossless | 2-3x |

### Quantization matrices (QM)

With the `encode-imazen` feature, quantization matrices are enabled by default.
QM applies frequency-dependent quantization weights that save **5-12% file size**
at q≤50 and roughly break even on size at high quality. Quality impact is small:
within ±0.4 zensim of QM-off from q=70 onward, and ≤2 zensim points at low q
(measured across 5 CID22 test images at speed 6).

QM is gracefully disabled for lossless encoding (`with_lossless(true)`); at
quality=100 the underlying encoder also detects that all selected QM levels
collapse to identity and clears the QM signaling, producing output equivalent
to QM-off.

```rust,ignore
// QM is on by default. To disable:
let config = EncoderConfig::new()
    .quality(80.0)
    .with_qm(false);
```

### TX RDO (quality-priority, optional)

At speed ≥ 6 the encoder skips the per-block transform-type RDO search
and uses DCT-DCT only for intra blocks. Forcing the full search back on
is an opt-in quality knob:

```rust,ignore
let config = EncoderConfig::new()
    .quality(95.0)
    .with_qm(true)
    .with_rdo_tx_decision(Some(true)); // archival / one-shot encode
```

<!-- crates.io:skip-start -->
Measured trade on a 63-image stills corpus (CID22, speed 6, with QM on):

| Config | Mean BD-Rate vs upstream rav1e | Encode time |
|---|---|---|
| `with_qm(true)` (default) | −10.1 % | 1.0× |
| `with_qm(true).with_rdo_tx_decision(Some(true))` | −10.3 % | ~3.0× |
<!-- crates.io:skip-end -->

Mean gain over QM-only is small (~0.2 % BD-rate), but per-image gains
range up to −31 %. Recommended only for archival / one-shot encodes,
not bulk web pipelines.

### Bit depth

The encoder matches output bit depth to input type by default:

- `encode_rgb8` / `encode_rgba8` → 8-bit AV1
- `encode_rgb16` / `encode_rgba16` → 10-bit AV1

Override with `.bit_depth(EncodeBitDepth::Ten)` or
`.bit_depth(EncodeBitDepth::Twelve)` for explicit 10/12-bit native output.
Automatic routing chooses **zenav1-svt** by default when eligible and falls
back to **zenav1-aom** (with `zenav1-aom-encode`, still-only) or **zenravif**
where needed. All three support 12-bit Profile 2 stills. For 12-bit
animation use zenravif. Packed RGB16 input spans 0..65535. The encoder
scales these samples to the requested coded precision. Lossless coding
preserves those codes, so arbitrary 16-bit samples can still lose precision.

The zencodec animation adapter preserves exact rational frame durations and
source color interpretation. Admission rejects incompatible dimensions,
precision/color changes, unknown color without a profile, and cumulative
resource-limit violations before retaining the new frame. Input frames and
compressed output remain buffered. Job cancellation remains attached to an
animation decoder, and borrowed finish cancellation reaches native zenravif
work. Skipped decode frames count toward limits and retain their source index.

### Decoder output depth

The decoder outputs at the AV1 bitstream's native bit depth. Files encoded
at 10-bit (common from other encoders that default to 10-bit) produce 16-bit
`PixelBuffer` output. Use `prefer_8bit(true)` to downscale to 8-bit:

```rust,ignore
let config = DecoderConfig::new().prefer_8bit(true);
let image = decode_with(&avif_data, &config, &Unstoppable).unwrap();
// image is Rgb8 even if the AV1 bitstream was 10-bit
```

## Features

| Feature | Description |
|---|---|
| *(default)* | Pure-Rust decode via rav1d-safe (`#![forbid(unsafe_code)]` in `zenavif` and `zenavif-parse`; transitive `rav1d-disjoint-mut` uses `unsafe` for disjoint slice tracking). |
| `encode` | AVIF encoding: zenav1-svt (preferred automatically) and zenravif, pure Rust |
| `encode-svt-only` | Enables SVT encoding without pulling in zenravif or zenrav1e. Use with `--no-default-features` for a slim Wasm build. |
| `encode-ravif` | Enables zenravif encoding independently of SVT. |
| `encode-asm` | Encoding with hand-written assembly (fastest, uses unsafe) |
| `encode-threading` | Multi-threaded encoding |
| `encode-imazen` | zenravif extras (QM, VAQ, still-image tune, lossless) |
| `zenav1-svt` | Synonym of `encode` (zenav1-svt is always built with it); kept for existing manifests |
| `zenav1-aom` | EXPERIMENTAL second AV1 KEY-frame **decode** backend via zenav1-aom (`DecodeBackend::Zenav1Aom`). `zenav1-aom-decode` is an additive synonym. |
| `zenav1-aom-encode` | Experimental AOM still encoder for 8/10/12-bit 4:2:0, 4:2:2, 4:4:4, grayscale and auxiliary alpha. RGB identity requires 4:4:4. |
| `media` | `zencodec-media` `Av1VideoDecoder` session over `rav1d-safe` |
| `media-encode` | Implies `media`; adds `Av1VideoEncoder` over `zenrav1e` and `zenav1-svt` (enable `encode` too for still-image encoding) |
| `unsafe-asm` | Decoding with hand-written assembly via C FFI (fastest, uses unsafe) |

## Building

```bash
# Default safe decoder
cargo build --release

# With encoding
cargo build --release --features encode

# Fast assembly decoder (uses unsafe + C FFI)
cargo build --release --features unsafe-asm

# Run tests
cargo test

# Run with test vectors
just download-vectors
just test-integration
```

Development pushes and pull requests run formatting and Clippy. To run the test
suite and link-u corpus checks, select **Actions → CI → Run workflow** and choose
the branch or tag. The default manual run uses Linux. Enable **Include Linux
ARM64, macOS, and Windows** for the full platform matrix. Release tags use the
full matrix.

```bash
gh workflow run ci.yml --repo imazen/zenavif --ref <branch>
gh workflow run ci.yml --repo imazen/zenavif --ref <branch> -f all_platforms=true
```

## Content-aware preset branching (`content-analysis`, off by default)

For zero-model, rule-based content classification without bundled weights or
trained tables, enable `content-analysis`. It classifies an image into
`Photo`, `FlatIllustration`, `ScreenUiText`, or `Hybrid` from seven live
`zenanalyze` Tier-1 features (or reuses a caller-supplied
`zenanalyze_api::Offer` without re-reading pixels) and applies backend-scoped
coding-tool presets (`EncoderConfig` keeps caller chroma and tuning outside
the explicit target backend, and never touches lossless configs):

```rust,ignore
use zenavif::{Av1Backend, ChromaBranching, ContentBranchingPlan, EncoderConfig};

let plan = ContentBranchingPlan::for_rgb8(&rgb8, width, height, None);
let config = plan.apply_to_config(
    EncoderConfig::new().backend(Av1Backend::Zenav1Aom).quality(80.0),
    ChromaBranching::AutoAom444,
);
```

## Backend + knob auto-tuning (`auto-tune`, off by default)

Given one image, a quality target and an optional time budget, choose the
AV1 **backend** *and* its knobs — and say what that choice is expected to
cost.

```rust,ignore
use zenavif::backend_tuner::{AvifTuning, StubTuner, TuneRequest};
use zenavif::QualityTarget;

// Measured defaults, no model file. Swap for
// `AvifTuner::from_bytes(&bake)` when you have a trained bake; nothing
// below this line changes.
let tuner = StubTuner::new();

let req = TuneRequest::new(QualityTarget::Zensim(82.0), width, height)
    .with_time_budget_ms(250.0);
let tuned = tuner.tune(&rgb8, None /* or Some(&offer) */, &req)?;

// tuned.backend(), tuned.config(), tuned.expected_wall_ms(),
// tuned.expected_bytes(), tuned.margin(), tuned.source()
let avif = zenavif::encode_rgb8(img, tuned.config(), stop)?;
```

**No bundled weights.** Nothing in `backend_tuner` `include_bytes!`s a
model — the bake is always the caller's. Bundling one would be a separate,
user-gated proposal.

**Two implementations, one trait, and the answer always says which.**
`AvifTuner` reads a ZNPR v3 bake; `StubTuner` is a table of measured
defaults so a consumer can integrate the whole path before a bake exists.
`AvifTune::source()` reports `Model` or `Stub`, so a log line can never
misattribute a table lookup to a prediction.

**What the stub actually decides**, and on what evidence:

- **Reach** — at a high target it prefers zenravif. svt-as-configured
  cannot reach ssim2 90 on **16 of 32** campaign references at any q or
  speed (6/6 plots, 5/5 screenshots); zenravif misses on 1 of 32.
- **Time** — under a budget it takes the fastest cell that fits, from the
  20-row `alpha + beta * MP` table transcribed from the committed speed
  instrument. At 1 MP and speed 6 that is 66 ms (svt) against 2,971 ms
  (zenravif).

When the two conflict the **budget wins** — a caller who asked for 100 ms
must not be handed a 2-second encode because the tuner preferred a
different backend.

**What it deliberately does *not* set**, because the campaign says a blind
default would be wrong: `scm=3` (byte-identical to the control at every
product-reachable speed below 7, and its famous −50% is the median over
the 31% of cells where it fires), `svttune=3` (largest single main effect
at −7.69%, but it regresses 8 of 30 images), and the QM window (a real
win that **inverts on plots** and is categorical, not ordinal). Those are
per-image decisions — which is what a trained bake is for. Each one has a
test asserting the stub leaves it alone.

**Knobs are backend-scoped and never conflated.** `tune=still|psycho` is
rav1e's enum; `svttune=<u8>` is SVT's numeric tune; the QM *window* exists
only on SVT. A knob on the wrong backend is a load error, and a cell
declaring SVT knobs on a build without `__expert` is refused rather than
encoded with the knobs dropped — the failure mode this guards against
cost the DOE 8,972 cells before anyone noticed
([zenav1-svt#17](https://github.com/imazen/zenav1-svt/issues/17)).

Bake contract: [`docs/AUTOTUNE_CONTRACT.md`](docs/AUTOTUNE_CONTRACT.md).
Gates: `tests/backend_tuner_integration.rs` (add `zenav1-svt` to make the
routing gates bite — with one backend built there is nothing to route
between).

## Production Supply Chain

The crates a production build pulls in, by feature. The `*-asm` features additionally opt into hand-written assembly.

| Crate | When | Purpose |
|---|---|---|
| `rav1d-safe` | always | AV1 decoding (safe-Rust port of dav1d) |
| `zenavif-parse`, `zencodec`, `zenpixels`, `zenpixels-convert`, `linear-srgb` | always | Imazen: AVIF container parsing, codec interfaces, pixel buffers and color conversion |
| `enough`, `almost-enough`, `how-far`, `whereat` | always / `zencodec` | Imazen: cooperative cancellation, progress reporting, and error locations |
| `archmage`, `magetypes`, `safe_unaligned_simd` | always (internal) | Imazen: safe SIMD dispatch; not part of the public API |
| `imgref`, `rgb`, `bytemuck`, `thiserror`, `log` | always | image views, pixel types, safe casts, error types, logging |
| `zenav1-svt`, `zenravif`, `zenavif-serialize`, `zenmeta` | `encode` | Imazen: the two AV1 encoders, AVIF writing, metadata |
| `zencodec-media` | `media` / `media-encode` | Imazen: AV1 video decoder/encoder session traits (`Av1VideoDecoder`, `Av1VideoEncoder`) |
| `zenav1-aom` | `zenav1-aom*` | Imazen: experimental AOM decode/encode backend |
| `zenanalyze`, `zenanalyze-api` | `content-analysis` / `auto-tune` | Imazen: live Tier-1 image feature extraction and offer reuse |

## Workspace & release tags

This repository is a Cargo workspace hosting [zenavif](https://crates.io/crates/zenavif) (repo root), [zenravif](https://crates.io/crates/zenravif) (`crates/zenravif/`), [zenavif-parse](https://crates.io/crates/zenavif-parse) (`zenavif-parse/`), and [zenavif-serialize](https://crates.io/crates/zenavif-serialize) (`zenavif-serialize/`). The AVIF container crates were absorbed with full histories on 2026-07-16; release tags are crate-prefixed (`zenavif-vX.Y.Z`, `zenavif-parse-vX.Y.Z`, `zenavif-serialize-vX.Y.Z`), and historical tags retain their `avif-parse-v*` / `mp4parse-v*` lineage prefixes. Run `git submodule update --init` once per checkout for `zenavif-parse`'s corpus tests. `zenmp4` moved with full history to [imazen/zenvideo](https://github.com/imazen/zenvideo).

## Credits

This project builds on excellent work by others:

- **[rav1d](https://github.com/memorysafety/rav1d)** (BSD-2-Clause) — Pure Rust AV1 decoder (Rust port of [dav1d](https://code.videolan.org/videolan/dav1d)). Provides the AV1 decoding backend via its managed safe API.

- **[zenavif-parse](https://crates.io/crates/zenavif-parse)** (MIT/Apache-2.0) — AVIF container parser for extracting image items and metadata from the ISOBMFF container.

- **[yuv](https://crates.io/crates/yuv)** (MIT) — YUV to RGB color conversion.

- **[libavif](https://github.com/AOMediaCodec/libavif)** (BSD-2-Clause) — Reference AVIF implementation used for pixel-level verification and behavioral reference.

## License & Support
Dual-licensed: [AGPL-3.0](https://github.com/imazen/zenavif/blob/main/LICENSE-AGPL3) or [commercial](https://github.com/imazen/zenavif/blob/main/LICENSE-COMMERCIAL).

I've maintained and developed open-source image server software — and the 40+
library ecosystem it depends on — full-time since 2011. Fifteen years of
continual maintenance, backwards compatibility, support, and the (very rare)
security patch. That kind of stability requires sustainable funding, and
dual-licensing is how we make it work without venture capital or rug-pulls.
Support sustainable and secure software; swap patch tuesday for patch leap-year.

[Our open-source products](https://www.imazen.io/open-source)

**Your options:**

- **Startup license** — $1 if your company has under $1M revenue and fewer
  than 5 employees. [Get a key →](https://www.imazen.io/pricing)
- **Commercial subscription** — Governed by the Imazen Site-wide Subscription
  License v1.1 or later. Apache 2.0-like terms, no source-sharing requirement.
  Sliding scale by company size.
  [Pricing & 60-day free trial →](https://www.imazen.io/pricing)
- **AGPL v3** — Free and open. Share your source if you distribute.

See [LICENSE-COMMERCIAL](https://github.com/imazen/zenavif/blob/main/LICENSE-COMMERCIAL) for details.

## AI-Generated Code Notice

Developed with AI assistance (Claude, Anthropic). Not all code manually reviewed — review critical paths before production use.

## Part of the Imazen Ecosystem

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · **zenavif** · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [zentiff] · [ultrahdr] |
| Internals & compression | [rav1d-safe] · [zenavif-parse] · [zenavif-serialize] · [zenav1-svt] · [zenflate] · [zenzstd] · [zenhash] |
| Processing & color | [zenresize] · [zenquant] · [zenblend] · [zenfilters] · [zensally] · [zentone] · [zenpixels] · [zenpixels-convert] · [linear-srgb] · [garb] · [zenyuv] · [lcms] |
| Pipeline, metrics & ML | [zenpipe] · [zencodec] · [zencodecs] · [zenlayout] · [zennode] · [zenwasm] · [zensim] · [zensim-regress] · [fast-ssim2] · [butteraugli] · [zenanalyze] · [zenpredict] · [zenpicker] · [zenanalyze-api] · [imazen-26] |
| Rust foundations | [archmage] · [magetypes] · [magemath] · [enough] · [how-far] · [how-far-really] · [whereat] · [zenbench] · [winarm-cpufeatures] · [cargo-copter] · [cargo-read] |
| Products & catalog | [Imageflow] ([.NET][imageflow-dotnet] · [Node][imageflow-node] · [Go][imageflow-go]) · [Imageflow Server] · [ImageResizer] (C#) · [All 80+ crates & support tiers](https://www.imazen.io/open-source) · [All Products Pack](https://www.imazen.io/pricing) |

<sub>¹ 100% safe, pure-Rust codecs</sub>

[Imazen Open Source](https://www.imazen.io/open-source) · [All Products Pack ($1+)](https://www.imazen.io/pricing) · [@imazen](https://github.com/imazen) · [@lilith](https://github.com/lilith) · [lib.rs/~lilith](https://lib.rs/~lilith)

[zenjpeg]: https://github.com/imazen/zenjpeg
[zenpng]: https://github.com/imazen/zenpng
[zenwebp]: https://github.com/imazen/zenwebp
[zengif]: https://github.com/imazen/zengif
[zenjxl]: https://github.com/imazen/zenjxl
[zenjxl-decoder]: https://github.com/imazen/zenjxl-decoder
[jxl-encoder]: https://github.com/imazen/jxl-encoder
[zenbitmaps]: https://github.com/imazen/zenbitmaps
[zentiff]: https://github.com/imazen/zenextras
[ultrahdr]: https://github.com/imazen/ultrahdr
[rav1d-safe]: https://github.com/imazen/rav1d-safe
[zenavif-parse]: https://github.com/imazen/zenavif
[zenavif-serialize]: https://github.com/imazen/zenavif
[zenav1-svt]: https://github.com/imazen/zenav1-svt
[zenflate]: https://github.com/imazen/zenflate
[zenzstd]: https://github.com/imazen/zenzstd
[zenhash]: https://github.com/imazen/zenhash
[zenresize]: https://github.com/imazen/zenresize
[zenquant]: https://github.com/imazen/zenquant
[zenblend]: https://github.com/imazen/zenblend
[zenfilters]: https://github.com/imazen/zenpipe
[zensally]: https://github.com/imazen/zensally
[zentone]: https://github.com/imazen/zentone
[zenpixels]: https://github.com/imazen/zenpixels
[zenpixels-convert]: https://github.com/imazen/zenpixels
[linear-srgb]: https://github.com/imazen/linear-srgb
[garb]: https://github.com/imazen/garb
[zenyuv]: https://github.com/imazen/zenjpeg
[lcms]: https://github.com/imazen/lcms
[zenpipe]: https://github.com/imazen/zenpipe
[zencodec]: https://github.com/imazen/zencodec
[zencodecs]: https://github.com/imazen/zenpipe
[zenlayout]: https://github.com/imazen/zenpipe
[zennode]: https://github.com/imazen/zennode
[zenwasm]: https://github.com/imazen/zenwasm
[zensim]: https://github.com/imazen/zensim
[zensim-regress]: https://github.com/imazen/zensim
[fast-ssim2]: https://github.com/imazen/fast-ssim2
[butteraugli]: https://github.com/imazen/butteraugli
[zenanalyze]: https://github.com/imazen/zenanalyze
[zenpredict]: https://github.com/imazen/zenanalyze
[zenpicker]: https://github.com/imazen/zenanalyze
[zenanalyze-api]: https://github.com/imazen/zenanalyze
[imazen-26]: https://github.com/imazen/imazen-26
[archmage]: https://github.com/imazen/archmage
[magetypes]: https://github.com/imazen/archmage
[magemath]: https://github.com/imazen/archmage
[enough]: https://github.com/imazen/enough
[how-far]: https://github.com/imazen/how-far
[how-far-really]: https://github.com/imazen/how-far
[whereat]: https://github.com/lilith/whereat
[zenbench]: https://github.com/imazen/zenbench
[winarm-cpufeatures]: https://github.com/imazen/winarm-cpufeatures
[cargo-copter]: https://github.com/imazen/cargo-copter
[cargo-read]: https://github.com/imazen/cargo-read
[Imageflow]: https://github.com/imazen/imageflow
[Imageflow Server]: https://github.com/imazen/imageflow-dotnet-server
[ImageResizer]: https://github.com/imazen/resizer
[imageflow-dotnet]: https://github.com/imazen/imageflow-dotnet
[imageflow-node]: https://github.com/imazen/imageflow-node
[imageflow-go]: https://github.com/imazen/imageflow-go
