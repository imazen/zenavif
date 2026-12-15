# Changelog

## [Unreleased]

## [0.7.1] - 2026-12-14

### Added
- Sparse sans-I/O box header (`BoxHeader`) and metadata parser API (`sparse`), unified `meta_graph` item-graph parsing, and `SeekableAnimationParser`.

### Changed
- Encapsulate `BoxHeader` and eliminate unbudgeted `idat` copies; binary-search `mdat` extents and release dead track `idat` storage earlier.
- Exclude `examples/*.rs` from the published `.crate` package `include` list.

### Fixed
- Harden eager parser memory budgets (`moov`+`idat` constructor peak, exact-size `idat` accounting, `stts`/EXIF/layer/`iloc` DAG bounds), strict `clap` validation, 2D overlay mono coverage bounds, and `EINTR` retries on box reads.

## [0.7.0] - 2026-12-10

### Fixed
- Derive finite animation play counts from track and edit-list durations instead of treating every repeating edit list as infinite (`ca4befd3`).
- **`base_q_idx` / `lossless` were read from the wrong bit offset on
  `reduced_still_picture_header` streams — which is what still-AVIF encoders
  emit** (imazen/zenavif#46). `parse_frame_header_quantization`'s
  `uncompressed_header()` walk returned early for reduced-still streams,
  consuming *zero* bits, on the premise that the spec's reduced branch implies
  every field. AV1 spec 5.9.2 only infers the fields *inside* that branch;
  `disable_cdf_update`, `allow_screen_content_tools` (and the `force_integer_mv`
  / `allow_intrabc` bits it gates), `superres_params()`'s `use_superres` and
  `render_size()`'s `render_and_frame_size_different` are all still coded. A
  typical still AVIF therefore left 3 bits unconsumed, and because `tile_info()`
  is frame-size dependent the misalignment landed on a different `base_q_idx`
  byte for each image size — one `cq=32` encode read back 48/64/0/72 instead of
  128. Found by imazen/zenav1-aom's AVIF container round-trip, against a frame
  header writer proven bit-exact to `aomenc`.

  Four more bit-walk transcription errors in the same fork-added frame-header
  probe are fixed with it, each of which also moved `base_q_idx` / `lossless`:
  `error_resilient_mode` and `refresh_frame_flags` are inferred (not coded) for
  a shown `KEY_FRAME`, so the walk was over-reading 9 bits on the *non*-reduced
  still path; `disable_frame_end_update_cdf` is coded when CDF updates are on
  and was never read; `allow_intrabc` is gated on `UpscaledWidth == FrameWidth`,
  so a superres-scaled frame over-read a bit; and in `quantization_params()`
  the sequence-level `separate_uv_delta_q` gates a `diff_uv_delta` *bit* (it is
  that bit, not the sequence flag, which decides whether the V deltas are coded
  separately), while `using_qmatrix` is coded for every plane count, not only
  when chroma is present.

  Container extraction (`primary_data()`) and every sequence-header field of
  `primary_metadata()` were never affected. Gated by 11 generated-fixture
  round-trip tests in `obu.rs` (`frame_header_walk_tests`) that build
  spec-shaped OBUs with a bit writer and assert the reader lands on the same
  offsets; 9 of the 11 fail without this change. No public API change.

- **The extended `pixi` form parses under strict validation, and a mislabelled
  `essential` flag on a *supported* property no longer rejects the file.** Two
  narrow changes, both made so the parent `zenavif` crate's decoders could stop
  passing `DecodeConfig::lenient(true)` (see the root changelog for how that
  opt-out lost its justification in a refactor and survived for months).

  Measured across the 227 AVIF files in the repo's corpus, leniency changed the
  parse outcome for exactly two, and these are their two causes:

  - `read_pixi` now reads its own full-box header instead of going through
    `read_fullbox_version_no_flags`, and accepts `flags == 1` — the extended
    `pixi` marker — skipping the extension payload that follows the per-channel
    depths. Any *other* non-zero flags value is still rejected in strict mode,
    so this is not "pixi may carry whatever flags it likes". Required by
    `tests/vectors/libavif/extended_pixi.avif`, whose `pixi` carries
    `flags = 0x000001`, `num_channels = 3`, depths 8/8/8 and 6 trailing bytes.
    Note this corrects a long-standing comment in this file: the trailing-bytes
    tolerance was *not* what that fixture tripped first — the flags check was.
    Both halves are mutation-verified as load-bearing (removing the flags
    acceptance fails with `expected flags to be 0`; removing the payload skip
    fails with `unread box content or bad parser sync`).
  - A property in `MUST_BE_ESSENTIAL` that is present but *not* marked
    essential is now warned about rather than rejected. That arm sits inside
    `is_supported`, so it fires only for properties this parser models and the
    caller applies either way; the `essential` flag exists to stop a reader
    rendering an item whose properties it cannot honour, which is the
    *unsupported*-property arm — and that one is enforced unconditionally.
    Required by `tests/vectors/libavif/clap_irot_imir_non_essential.avif`.

  Lenient mode is unchanged in both cases. Strict mode is otherwise untouched:
  non-zero reserved flags outside `pixi`, `a1lx` marked essential, and unknown
  properties marked essential are all still hard errors. Pinned by
  `tests/parser_leniency_scope.rs` in the root package. (`ea738f5`, rationale
  wording corrected in `246e035`.)
- **`tests/fuzz_regression.rs` was replaying zero seeds and reporting success**
  (`tests/fuzz_regression.rs`, `fuzz/regression/README.md`, `Cargo.toml`). It
  calls `zenutils_fuzz::RegressionSuite`, whose published `0.1.0` `run()`
  treats a missing *or empty* seed directory as a silent no-op — and this
  corpus holds only its `README.md`. So the suite ran nothing, passed green,
  and its output was indistinguishable from a corpus that ran clean; deleting
  the directory outright would not have changed that. The empty corpus is the
  honest state, not an oversight: this harness and its README were added
  together as a template ported from zenwebp *before* any crash existed to put
  in it, `fuzz/artifacts/` does not exist, and no fuzz-found fix appears in
  this changelog. What was missing was making that a *checked* fact. The suite
  now declares `.min_seeds(0)` and prints a `RegressionReport`: zero seeds is
  accepted, but the seed directory must exist and be readable, so "no seeds
  yet" cannot silently become "the seeds were deleted" or "the directory was
  renamed"; the count is asserted exactly, so adding a seed without bumping
  `TRACKED_SEEDS` fails (the corpus README now documents that as a step). The
  guard mirrors the `min_seeds` / `RegressionReport` API landing in
  `zenutils-fuzz` but is kept in-file, because that API is **not published** —
  crates.io still has `0.1.0`; the dev-dependency is retained with a comment so
  migration is deleting the local module and restoring the import, builder
  chain unchanged. Mutation-verified: renaming `fuzz/regression/` now fails
  (it previously passed), and dropping a file into the empty corpus fails with
  `left: 1, right: 0` — which also demonstrates that both `parse` and
  `parse_limited` entry points are wired up and would replay a seed the moment
  one exists.

### Added
- `AvifParser::has_alpha_aux_items()` — true when ANY item carries the CICP
  alpha `auxC` property, including per-tile alpha items and alpha grid items
  that `alpha_data()` (primary-item `auxl` only) cannot see. Lets grid decode
  paths refuse files whose transparency they cannot honor (imazen/zenavif#40).

### Changed (BREAKING)
- **`Error` is now `#[non_exhaustive]`.** A `match` on `zenavif_parse::Error`
  outside this crate needs a wildcard arm (`_ => …`) so future variants are
  not breaking. Most callers only display the error or check one variant with
  `matches!`, which needs no change. To migrate, add the arm, or match on
  `err.error().category()` (the `CategorizedError` taxonomy) when you route
  errors by kind.
- **Error results now carry a `whereat` source location.** The public
  `Result<T, E = Error>` alias is now `Result<T, E = whereat::At<Error>>`, so
  every error returned from the parser records the file:line where it
  originated (server-side production debuggability). All ~147 error origins in
  the box/ILOC/OBU/sample-table/grid state machines are tagged via `at!()`, and
  foreign errors (`bitreader`, `io`, `TryReserve`, `TryFromInt`) capture
  location at the propagation site. Callers matching on the bare `Error` must
  now unwrap the `At` first — `err.error()` borrows `&Error`, `err.decompose().0`
  owns the `Error`. The underlying `Error` enum, its variants, and parsing
  behavior are unchanged.

### Added
- **Expose primary-item `ispe` dimensions without AV1 fallback.**
  `AvifParser::spatial_extents()` returns the container-declared width and height
  as `ImageSpatialExtents`, or `None` when the primary item has no associated
  `ispe` property. The accessor never parses the AV1 payload.
- **Adopt the `zencodec` `CategorizedError` taxonomy (PR #103), on the released
  `zencodec 0.1.26`.** `Error` now `impl zencodec::CategorizedError` with
  `codec_name() == Some("zenavif-parse")` (a `&self` method, not an associated
  const, so the trait stays dyn-compatible) and an exhaustive `category()`
  mapping every variant to one coarse `zencodec::ErrorCategory`, so consumers
  route on the category (HTTP status, retry policy, logging) without naming
  the enum. `zencodec` 0.1.26 ships `ErrorCategory` as an origin-first,
  two-level enum rather than the flat enum PR #103 first landed against (a
  same-day reshape landed on `zencodec` main before the crates.io publish —
  see the Fixed entry below). Mapping: `InvalidData` / `NoMoov` →
  `Image(ImageError::Malformed)`; `Unsupported` →
  `Image(ImageError::Unsupported(UnsupportedImageKind::Feature))`;
  `UnexpectedEOF` → `Image(ImageError::UnexpectedEof)`; `Io` →
  `Io(CodecIoKind::opaque())`; `OutOfMemory` →
  `Resource(ResourceError::OutOfMemory)`; `ResourceLimitExceeded` →
  `Resource(ResourceError::Limits(_))` with the precise `LimitKind` recovered
  by matching the variant's `&'static str` label against the fixed set this
  crate constructs: the reader-side input-byte cap → `InputSize`; the tracked
  eager-parse peak-allocation cap → `Memory`; the megapixel cap →
  `TotalPixels`; the animation-frame-count cap → `Frames`; the grid-tile-count
  cap (no dedicated `LimitKind`) → `Pixels` as the true fallback; any future
  unrecognized label also falls back to `Pixels`; `Stopped(r)` delegates to the
  zencodec `StopReason` arm (`Stopped(Cancelled)` / `Stopped(TimedOut)`). The
  blanket `impl CategorizedError for At<E>` forwards both axes through the
  crate's `whereat::At<Error>` results. `zencodec` is a hard dependency here
  (the legacy `zencodec` cargo feature is a deprecated no-op), so the impl is
  unconditional. Additive (`#[non_exhaustive]` enum + opt-in trait).
- **Reader entry points accept unsized readers (`&mut dyn Read`)** (c1c95e5,
  parity with upstream avif-parse 8fc5fe0). `AvifParser::from_reader[_with_config]`
  and the deprecated `read_avif[_with_options/_with_config]` now bound on
  `Read + ?Sized`, so a `&mut dyn Read` trait object works without a generic
  monomorphization per concrete reader. Pure bound relaxation — non-breaking.

### Changed
- **README overhauled and split for crates.io.** `readme` now points to a
  generated, badge-free `README.crates.md`; the GitHub `README.md` keeps the
  full badge row, gains a Quick start, and ends with the canonical crosslink
  footer. Docs/packaging only — no API or behavior change.
- **Dev build: `env_logger` no longer pulls its default features** (3976225,
  parity with upstream avif-parse 24ea3a2). Test logging only uses the builder
  API, so dropping `auto-color`/`humantime`/`regex` trims the test-only
  dependency graph with no behavior change. Library deps are unaffected.
- **`iloc` item loading moves a whole-mdat extent instead of realloc+copy**
  (c2a92f0, parity with upstream avif-parse 440760b). When a single-extent item
  covers an `mdat` exactly and the destination buffer is still empty, the mdat's
  buffer is moved (`mem::take`) rather than allocating a new buffer and copying.
  Multi-extent items still append. Output is byte-identical. (The zero-copy
  `AvifParser` path already returns `Cow::Borrowed` for single extents; this
  helps the owned-copy eager path.)

### Fixed
- **`category()` mapping ported from the flat `ErrorCategory` PR #103 first
  landed against to the two-level origin-first shape `zencodec` 0.1.26
  actually shipped** (`Image`/`Request`/`Resource`/`Policy`/`Stopped`/`Io`/
  `Internal`, each wrapping its own leaf enum). The temporary
  `[patch.crates-io]` pin to the `cancellation-classification-99` branch
  predated a same-day reshape on `zencodec` main, so the flat names this
  crate's mapping (and tests) originally used — `MalformedImage`,
  `UnsupportedImageFeature`, `UnexpectedEof`, `LimitsExceeded(_)`,
  `Cancelled`/`TimedOut` as bare top-level variants — never existed in the
  released crate and would not have compiled against it. Every arm maps to
  the same semantic bucket as before, just nested (e.g.
  `LimitsExceeded(InputSize)` → `Resource(Limits(InputSize))`); no parsing or
  classification behavior changed. Landed together with the dependency swap
  from the temporary git-patch to the real `zencodec 0.1.26` release, so this
  is a same-cycle correction — zenavif-parse has not shipped either shape.
- **`category()` no longer collapses every `ResourceLimitExceeded` into a
  single `LimitsExceeded(Pixels)`** (4c41181d). The still-unreleased taxonomy
  impl above originally mapped all 5 resource-cap labels this crate
  constructs to one representative `LimitKind`; it now matches the label
  text to recover the precise kind (`InputSize` / `Memory` / `TotalPixels` /
  `Frames`, with `Pixels` retained as the true fallback for grid-tile-count
  and any future label). Landed before the taxonomy impl ships in a
  release, so this is a same-cycle correction, not a behavior change for
  any published version.
- **docs(readme): document color/CICP extraction + `primary_data()` OBU contract + error/metadata type names** — found by an insulated external-developer (README-only) usability test. The README now shows how to read CICP/`nclx` (`color_primaries`/`transfer_characteristics`/`matrix_coefficients`/`full_range`) and embedded ICC via `color_info() -> Option<&ColorInformation>` (plus the `mdcv`/`clli`/`cclv`/`amve` HDR accessors), states the precise `primary_data()` byte contract (raw `mdat`/`idat` extent = the full AV1 OBU temporal unit with the sequence header inline, decoder-ready; `av1C` `configOBUs` not prepended; empty for a pure image sequence; grid-header bytes for a grid primary), and names the `Result`/`Error` (`whereat::At<Error>`, both `std::error::Error`) and `AV1Metadata` types. No code change.
- **`AuxiliaryTypeProperty::type_subtype` is now panic-proof by construction**
  (8a5b1be, parity with upstream avif-parse 3801195). The split-on-NUL used
  `split_at(pos)` + `&rest[1..]`; the indices were always in range given a
  `position()`-derived offset, so no panic was reachable, but the slicing now
  uses `split_at_checked` + `get(1..).unwrap_or(rest)` so a future refactor
  can't reintroduce one. Output is byte-identical.
- **i686/wasm32: `calculate_frame_duration` no longer overflows on a crafted
  `stts`.** The per-entry `current_sample += entry.sample_count as usize`
  accumulator (and its comparison) could overflow 32-bit `usize` from an
  attacker-controlled time-to-sample table, panicking in debug or wrapping in
  release on 32-bit targets. Now uses `saturating_add` — semantically identical
  on 64-bit (sums never approach `usize::MAX`), overflow-safe on 32-bit.
- **`size=0` (extends-to-EOF) boxes parse again** (imazen/zenavif#16,
  f3c9f043): the OOM clamp added in 4fdc077 bounds the box reader to the
  bytes actually available, but `skip_box_content` still compared the
  `u64::MAX` extends-to-EOF sentinel against the clamped reader and failed
  every such file with "box content size mismatch" — including all of
  libavif's Apple-style HDR gain-map vectors, which carry a size=0 `mdat`
  (10/57 of zenavif's corpus, validated 45/57 → 55/57). The sentinel now
  skips exactly the remaining bytes.
- The OOM clamp under-accounted the just-consumed header bytes, so a
  clamped box could report more `bytes_left()` than the reader can deliver.
  The content budget now subtracts the header first. Both behaviors pinned
  by `skip_box_content_accepts_size_zero_extends_to_eof` (f3c9f043).


### Added
- Versioned public-API surface snapshot at `docs/public-api/zenavif-parse.txt`,
  regenerated on every `cargo test` via `tests/public_api_doc.rs`
  (`ZEN_API_DOC=check` verifies in CI's clippy job, `=off` skips elsewhere).
  Justfile recipes `api-doc` / `api-doc-check`.

### Changed
- Added `CHANGELOG.md` to published package `include` list so release history ships with the crate.

### Changed
- `tests/fuzz_regression.rs` now uses the shared `zen-fuzz-regress`
  test-helper crate (DEDUP-J2). Behaviour is unchanged — same
  `fuzz/regression/` seeds, same two targets (`parse`, `parse_limited`),
  same panic-propagation failure semantics. The in-file `collect_seeds`
  scaffolding is now provided by `RegressionSuite`. Net shrinkage of
  the harness from ~440 LOC (legacy multi-test scaffolding) to ~40 LOC.

### QUEUED BREAKING CHANGES
- Restore `GainMapMetadata::writer_version: u16` field for ISO 21496-1
  round-trip fidelity. Removed in 0.6.2 to avoid a semver break; should
  come back with `#[non_exhaustive]` on `GainMapMetadata` in the next
  minor bump.

### Added

- `tests/fuzz_regression.rs` regression-harness template ported from
  zenwebp (DEDUP-J). Walks `fuzz/regression/` (incl. per-target subdirs)
  and runs every seed through `AvifParser::from_bytes` and
  `AvifParser::from_bytes_with_config` plus the parser's accessor methods
  on the stable toolchain — no nightly required. Created
  `fuzz/regression/README.md` documenting how to add minimized crash
  seeds.

## [0.6.2] - 2026-04-17

### Changed
- `zencodec` is now a required dependency; the `From`/`Into` impls between
  `GainMapMetadata` and `zencodec::GainMapParams` are always compiled (243ed6f).
  The `zencodec` feature is kept as a no-op for backward compatibility.
- `GainMapMetadata::writer_version` field removed — `to_bytes()` always emits
  writer_version=0. The field was added in unreleased code and never shipped;
  the parser still validates writer_version >= minimum_version on decode.
- Test suite no longer wraps parser calls in `catch_unwind`. A parser processing
  untrusted input must never panic, so any reintroduced `debug_assert` or unwrap
  surfaces as a loud test failure rather than a silently-swallowed panic
  (065bab2).

### Fixed
- Parser no longer panics on several malformed AVIF inputs (e4e8eca, #2).
- Accept `pict` in addition to `auxv` as the handler_type for animated alpha
  auxiliary tracks; some AVIF sequences use `pict` for the alpha track that
  references the color track via `tref`/`auxl` (7531df5, #1).
- `parse_tone_map_image` now honours ISO 21496-1 bit 3 (`FLAG_COMMON_DENOMINATOR`),
  reading the compact encoding and expanding each fraction to `(num, common_d)`
  form. Four previously-failing ISO 21496-1 fixtures (05, 06, 21, 22) now pass;
  added a 22-case fixture suite covering direction, channels, common-denom,
  negative values, boundary fractions, varied denominators, gamma, writer_version,
  and all-flags-combined cases (9ddab78, #4).
- Corrected the 0.6.0 entry's description of `zencodec` (the dep is unconditional,
  not an optional feature) and dropped an intra-doc link to `read_avif` that was
  unresolved in default-feature builds; replaced with plain backticks. Refreshed
  a stale inline comment near the ISO 21496-1 flag constants (f2224a2).

## 0.6.0 — 2026-04-01

### Added
- `GainMapMetadata::backward_direction` field (ISO 21496-1 flags byte bit 2). When true,
  the base image is HDR and the alternate rendition is SDR (reversed from the default).
  Previously this flag was silently ignored during parsing.
- `zencodec` From/Into conversions added: `From<&GainMapMetadata>` → `zencodec::GainMapParams`
  and the reverse `From<&zencodec::GainMapParams>` → `GainMapMetadata`. Rational fractions
  are encoded using the continued-fraction algorithm (matching libultrahdr's canonical form).
  Also provides `From<&GainMapChannel>` ↔ `From<&zencodec::GainMapChannel>`.

### Changed
- **Breaking:** `GainMapMetadata` has a new `backward_direction: bool` field. Code
  constructing this struct with struct literal syntax must add `backward_direction: false`
  (or the appropriate value). Parser output is not affected — the field is now populated
  from the ISO 21496-1 flags byte.

## 0.5.0

### Added
- `AvifGainMap` type bundling gain map metadata, AV1 data, and alt color info
- `AvifDepthMap` type for depth auxiliary image extraction (URN-based `auxl`/`auxC`)
- `AvifData::gain_map()` and `AvifData::depth_map()` convenience methods (eager feature)
- `AvifParser::gain_map()` and `AvifParser::depth_map()` methods
- AV1 frame header parsing for lossless/QP detection
- `AV1Metadata::base_q_idx` and `AV1Metadata::lossless` fields
- `SequenceHeaderObu::frame_width_bits` and `frame_height_bits` fields
- Fuzz targets (`fuzz_parse`, `fuzz_parse_limited`)

### Changed
- **Breaking:** `AV1Metadata` has two new fields (`base_q_idx`, `lossless`)
- **Breaking:** `AvifData` has new depth-related fields
- `c_api` feature now implies `eager`
- `enough` bumped to 0.4.2, `env_logger` to 0.11.10
- Test files excluded from published crate

### Fixed
- Removed `debug_assert!` panics on malformed AVIF input
- Capped pre-allocations to prevent OOM on malformed containers
- Replaced unchecked arithmetic with proper error handling
- Clippy warnings in frame header parser and range-contains lint

## 0.4.0

### Added
- `ChromaSubsampling` named struct with constants (`NONE`, `YUV420`, `YUV422`)
- `From<(bool, bool)>` and `From<ChromaSubsampling> for (bool, bool)` for compat

### Changed
- **Breaking:** `AV1Metadata::chroma_subsampling` field type changed from `(bool, bool)` to `ChromaSubsampling`
- `enough` dependency bumped to 0.4
- Edition 2024
- Comprehensive CI: 6-platform matrix, i686, WASM, Codecov

## 0.3.0

### Added
- **Gain map (tmap) and entity groups (grpl) support**
- **Essential property validation** and stsd track codec config
- **clli and mdcv HDR metadata parsing**
- Absorb upstream avif-parse v2.0.0

### Changed
- Precompute sample byte offsets for O(1) frame lookup
- Avoid double allocation in multi-extent and EXIF paths

### Fixed
- Eliminate all panic paths from core library
- `corpus_local_parser` robustness on constrained platforms

## 0.2.1

Publication prep release.

## 0.2.0

### Added
- EXIF/XMP item parsing via cdsc references
- Pure AVIF sequence support (without meta box)
- Multi-track animation support (color + alpha)
- clli, amve, a1op, lsel, a1lx box parsing
- ftyp brand exposure
- hdlr validation
- Warn on transformative properties on grid tiles
- Zero-copy streaming API (`AvifParser`)
- Resource limits (max items, max extents, max box depth)

### Changed
- Fork of avif-parse with zero-copy API as primary interface
- Edition 2024
- Semver-breaking API restructure

## 0.1.0

Initial fork release from avif-parse. Zero-copy AVIF container parser with
grid image, animation, and alpha plane support.
