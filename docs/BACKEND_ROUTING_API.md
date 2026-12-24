# Still routing, replay and support

The execution router selects and runs a supported backend. It currently has
**no calibrated RD/time ranking**: automatic selection keeps an eligible
preferred backend, otherwise uses a deterministic capability fallback: the
first of zenav1-svt, zenav1-aom, zenravif that supports the request. That
order comes from an exploratory probe, `benchmarks/backend_probe_2026-10-15.md`.
A 12-bit still can use zenav1-svt under the Zen policy. A 4:2:2 request
requires zenav1-aom. Explicit selection and `SvtParity` never fall back
after a refusal or encoder error.

## Inputs and settings

`backend_router::StillInput` distinguishes RGB8, RGBA8, RGB16, RGBA16,
Gray8 and Gray16. The grayscale entry points require `encode-mono`. Legacy
`PlanInput` converts to its corresponding RGB/RGBA kind without a breaking
field addition. `query_still_backends`, `validate_still_input` and
`resolve_route` accept either type. `ResolvedRoute::input_kind` retains the
exact kind; its encode methods reject a changed kind or dimensions.

```rust
use zenavif::{Av1Backend, EncodeChromaSubsampling, EncoderConfig};
use zenavif::backend_router::{Effort, RoutingRequest, StillInput};

let route = EncoderConfig::new()
    .backend(Av1Backend::Zenav1Svt)
    .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
    .quality(75.0)
    .threads(Some(1))
    .resolve_route(
        RoutingRequest::default().with_effort(Effort::new(0.7)?),
        StillInput::Rgb8 { width: 640, height: 480 },
    )?;
// route.encode_rgb8(image, stop) executes this configuration.
# Ok::<(), zenavif::backend_router::RouteError>(())
```

Normalized route effort selects a preset bucket. To name an exact preset,
apply `zencodec::encode::Effort::codec_specific(preset)` through
`AvifEncoderConfig` or `EncodeParams`. The exact SVT dial is -3 through 9.
Mainline parity starts at -1. Discover both wrapper and exact native efforts
through `supported_efforts()`. SVT -3 and -2 select Ratchet under Zen policy.
Primary grayscale honors the signed native preset. Auxiliary alpha uses
the wrapper speed. Exact requests choose the nearest wrapper preset with
ties toward slower effort.

Resolve an operating point for the actual pixel layout and dimensions before
ranking or encoding. `AvifCustomParams` carries the backend, coded format,
SVT tuning and Zenravif palette choice. A receipt can reapply its parameters
to its encoder template and retain both SVT speed controls.
`ResolvedRoute::resolved_fingerprint` and the shared operating point use
the same input-specific alias rules. Compare them within one build and image.
Use the portable replay key below for persisted cache identity.

The `auto-tune` bake consumer accepts `native=-3` or other exact native
efforts in cell labels. Use `palette=off`, `palette=auto` or `palette=always`
on Zenravif still cells. The consumer checks the actual input against the
resolved settings and collapses equivalent candidates. Native cells with
a time budget need a time prediction. The existing bake contract uses
Zensim targets. SSIMULACRA2 alignment and a wall-time deadline require
training and live verification for that metric and machine.

`EncoderConfig::with_svt_film_grain(SvtFilmGrainConfig)` exposes the C
model and denoiser or a supplied `SvtFilmGrainTable` on supported 8/10-bit
4:2:0 primary color. The auxiliary alpha image retains independent coding.
`SvtTune` exposes VQ, PSNR, SSIM, StillImage (IQ), MS-SSIM, VMAF and Ratchet
FilmGrain. VMAF is tune 5, which C parity refuses for all-intra stills.
Tune 6 selects Ratchet's FilmGrain rate-distortion mode. Grain signaling
uses the separate film-grain configuration.

## Portable replay and cache keys

Enable `routing-replay`. A route provides:

- `to_replay_json(implementation_id)` — complete schema-3 record of config,
  metadata/gain-map bytes, input kind/dimensions, policy, selection, effort,
  reference, native preset, enhancements and grain parameters.
- `ResolvedRoute::from_replay_json(json, implementation_id)` — restores the
  stored backend/configuration and revalidates support without rerouting.
  Schema-2 records use defaults for the new fields.
- `cache_key(implementation_id, pixel_digest)` — SHA-256 of the canonical
  record and caller-supplied SHA-256 of logical pixel samples. Exclude row
  padding from the pixel digest; include all channels and precision bits.

Use an immutable deployment-artifact/build-manifest digest as
`implementation_id`. It must identify zenavif, all backend/converter/muxer
revisions, actual dependency resolution (including patches), compiler options,
target and features. Package versions and branch names are insufficient.
The caller supplies it because a library cannot discover a consumer's real
build provenance. Matching arbitrary labels do not establish compatibility.

Pin a positive thread count before resolving. Export refuses host-dependent
thread defaults rather than inventing portability. Import refuses changed
identities/features, unknown schemas/fields, invalid native presets, non-finite
controls and contradictory policy/effort/enhancement records. Input checks
still apply at execution. The record is configuration, not pixels or a saved
bitstream; replay does not promise equivalence across different builds.

The wire-config macro destructures `EncoderConfig` exhaustively. Adding a field
without covering it in replay fails compilation. Grain-table conversions are
also exhaustive. JSON uses float-roundtrip parsing. Cache keys intentionally
retain configuration distinctions even when two requests happen to emit the
same bytes; the existing sweep fingerprint remains a separate alias reducer.

## Audited still adapter support

This table describes wrapper support, not everything the raw codecs can do.

### AOM still controls

`EncoderConfig::with_aom_tuning` and `AvifCustomParams::with_aom_tuning`
accept an `AomStillTuning` bundle. The PSNR default, IQ and SSIMULACRA2
are selectable. Palette and intra-block copy are independent switches.
The optional screen trial can use AOM's detector margin or a nomination
from the caller. It adds search work. Candidate selection should charge
that work to the same encode budget.

The AOM still path accepts 4:2:2 YCbCr at 8, 10 and 12 bits. RGB identity
uses 4:4:4. Fixed-denominator superres requires lossy PSNR tuning and
disables restoration on the color item. A supplied `AomFilmGrainTable`
applies to the primary item. Auxiliary alpha keeps its own settings.
Premultiplied output associates color before coding and signals that
association. Source-exact RGBA uses unassociated alpha.

**The zenav1-aom column is asserted, not maintained by hand.** Its rows are the
capabilities `tests/aom_roundtrip_loss.rs` sweeps: `the_support_query_agrees
_with_the_encode_path` (72 config x input pairs) and `the_router_query_agrees
_with_the_encode_path` (24 configurations through `query_still_backends`) both
require the answer here to equal what the encode path does, in both directions,
and `every_format_orders_least_lossy_first` measures the loss each row costs.
That coupling exists because these rows had gone stale in the refusing
direction: four of them said "refused" for capabilities the encoder had, and
the adapter's own matrix predicate refused the identity matrix on the exact
configuration whose `colr` box it fills with it.


| Requirement | zenravif | zenav1-svt | zenav1-aom |
|---|---|---|---|
| RGB8 / RGB16 | Yes, according to input and coded format | Yes, 4:2:0 or 4:4:4 | Yes, 4:4:4, 4:2:2 or 4:2:0 |
| RGBA8 / RGBA16 | Yes | Yes | Yes; auxiliary Cs400 full-range alpha item referenced by `auxl` |
| Gray8 / Gray16 | Yes | Yes, including native -3 and -2 with default monochrome tools | Yes, with luma mapped to coded range |
| Coded depth | 8/10/12 where input/model permit | 8/10/12 under Zen policy, subject to preset and tool support | 8/10/12 color and mono |
| Color subsampling | 4:4:4 / 4:2:0 where input/model permit | 4:4:4 / 4:2:0, with policy and preset constraints | 4:4:4 / 4:2:2 / 4:2:0 |
| Pixel range | Existing zenravif model/range validation | Full or limited YCbCr | Full or limited; identity and lossless force full |
| Explicit conversion matrix | Existing zenravif path | BT.601 color, full-range RGB identity at 4:4:4, unspecified mono | BT.601 color; identity (CICP 0) under the RGB model at 4:4:4; unspecified mono |
| ICC + explicit nclx | Owner muxer behavior | Both retained independently | Both retained independently |
| Transfer codes represented by shared muxer | Owner mapping | Full represented set 1/2/4–18 | Full represented set 1/2/4–18 |
| Exif/XMP, rotation/mirror, CLLI/mastering display | Existing paths | Existing paths, replayed | Existing paths, replayed |
| Source-lossless / gain map | Existing supported formats | Exact at coded precision for full-range 4:4:4 RGB identity or grayscale with unassociated alpha. Still gain-map byte carry supported | Lossless: yes, at 4:4:4 + RGB/identity + full range (measured bit-exact round trip); gain map: still-image byte carry |
| C film-grain model or table | No exposed route requirement | Wired for primary color | Supplied primary table |
| SvtParity / named C reference | Refused | Supported policy, subject to tracked parity divergences | Refused |
| Explicit Zen SVT enhancements | Refused | Opt-in, validated for policy, depth and subsampling | Refused |
| Zenravif palette override | Off, Auto or Always for stills | Refused | Refused |
| Zenravif fast-tier budgets | Primary lossy stills | Refused | Refused |
| Portable replay/cache identity | Yes with pinned build/threads | Yes, including native/reference/grain | Yes with pinned build/threads |
| Measured optimality report | Not exposed | Uncalibrated | Not exposed |

Unsupported matrices, primaries and foreign backend controls fail explicitly.
The existing automatic picker attaches its live quality and speed controls.
Palette recommendations can be applied explicitly to Zenravif stills.
Qualify each recommendation against the intended metric and time budget
before enabling it in a deployment bake.

## Corrections and verification

For packed integer still input, the source descriptor's narrow range controls
sample normalization before encoding. An explicit `EncodePixelRange` controls
the coded range. When no output range is specified, narrow input defaults to
limited coded range. The adapter retains full-range alpha. Zenravif's wide
limited-range path codes YCbCr, and its wide full-range path codes GBR.

The model-backed tuner checks input support and the requested time budget
before collapsing equivalent operating points. For aliases that fit, it
uses the lowest estimated runtime. An unmeasured cell cannot satisfy a
time budget. These estimates do not guarantee a deadline.

The AOM Gray8 regression was reproduced before correction: input 16 displayed
as 0. The adapter now maps full-range Gray8 to 16..235 luma, matching the stream's
limited-range flag. An exact displayed-sample gate covers 0/16/64/128/235/255.
The existing lossy coded-luma test now compares against studio-range source
samples, keeping its original error threshold.

Additional regressions cover strided grayscale across backends/depths,
unsupported-all/feature-off behavior, unchanged replayed bytes, metadata and
source/build-sensitive cache keys, malformed records, native -1, both references,
explicit enhancements and supplied grain with visible decoded output. ICC and
non-default nclx are tested independently on the shared serializer path. A
90-cell matrix covers three backends, three depths, two chroma requests and
five pixel entry points: query and encode agree, and every success decodes.
These are correctness checks, not a corpus RD or speed calibration.

Local gates: 416 passing library/integration tests with the full audited
control feature set (one pre-existing ignored probe test), five passing
replay tests without optional encoders/monochrome, and 89 serializer tests.
Library Clippy with the same control features passes with warnings denied.
The SVT companion passes 2631 workspace tests. These counts describe the
listed gates, not a claim that every repository feature was exercised.

Reproduction (serialize heavy jobs through `run-heavy`):

```sh
cargo test --features routing-replay,encode-imazen,encode-mono,zenav1-svt,zenav1-aom-encode,__expert,two-pass-butteraugli,two-pass-zensim,auto-tune --test resolved_routing --test svt_rs_backend --test aom_encode_backend --test validation --test bit_depth_request --lib
cargo test --features routing-replay --test resolved_routing
cargo test -p zenavif-serialize --lib
```

`SvtTuning::superres` exposes the native horizontal scaler for lossy 4:2:0.
The port constrains loop restoration and 10-bit denoising combinations.
The wider HDR-fork and video surface, and rate and runtime calibration, are
tracked separately.
The SVT source audit and native10 deferred-cell manifest live in
`zenav1-svt/rust/docs/API-SUPPORT-AUDIT-2026-09-08.md` and
`deferred-native10-parity.json`. AOM implementation work remains coordinated in
[zenav1-aom #16](https://github.com/imazen/zenav1-aom/issues/16).
