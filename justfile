# zenavif justfile

# Default recipe
default: check

# Check compilation (whole workspace: zenavif + zenavif-parse + zenavif-serialize)
check:
    cargo check --workspace --all-targets

# Build release
build:
    cargo build --release

# Run tests (whole workspace; zenavif-parse corpus tests need the submodules —
# `git submodule update --init` once per checkout)
test:
    cargo test --workspace

# Member-only test gates
test-parse:
    cargo test -p zenavif-parse --all-features

test-serialize:
    cargo test -p zenavif-serialize

# Fast local iteration on a SHARED/loaded box: bounds the test-harness's own
# thread count. Diagnosed 2026-07-13: plain `cargo test` spawns
# `--test-threads` = nproc (28 here), and several tests (anything touching
# ManagedAvifDecoder/AnimationDecoder with the default `DecoderConfig`)
# additionally let rav1d-safe auto-detect ITS OWN frame-threading pool
# (`Settings.threads = 0`) independently of the test-harness thread count —
# that pool is sized off the full system core count via rav1d-safe's own
# thread spawning, NOT rayon/OpenMP, so it does not respect
# RAYON_NUM_THREADS/OMP_NUM_THREADS (what `run-heavy`/`--jobs` cap). Under
# concurrent load from other heavy processes on the same box, the resulting
# oversubscription can make an individual test (observed:
# animated_avif_animation_frame_decoder_roundtrip) take 60s+ instead of its
# normal <10ms, even though nothing is actually hung — confirmed by running
# it alone (instant) vs. inside the full suite under load (stalls). Bounding
# `--test-threads` here caps the test-harness side of that oversubscription;
# it does not change rav1d-safe's own per-decoder thread count (that default
# is deliberate — see "rav1d-safe Threading Race Condition (RESOLVED)" in
# CLAUDE.md — so it is not something to change here).
# 2026-07-16 addendum: a second, distinct failure mode looked identical from
# the outside but WAS a hang — registry rav1d-safe 0.5.7's zenavif#30 tile-
# worker wedge (0 CPU ticks across all threads, a dead rav1d-worker, futex
# park forever). That one is fixed by the [patch.crates-io] rav1d-safe pin;
# telling them apart: oversubscription burns CPU, the wedge burns none.
test-fast:
    cargo test -- --test-threads=4

# Same as test-fast, with the encode feature (needed for encoder.rs / two_pass.rs / target_quality.rs coverage).
test-fast-encode:
    cargo test --features encode -- --test-threads=4

# AV1 decoder unit regressions, including word-width-independent OBU handling.
test-media-decoder:
    cargo test --locked --features media --lib media::

# AV1 packet validation and decoder metadata regressions.
test-media-packets:
    cargo test --locked --features media --lib media::tests::packet_

# Native delayed-frame configuration and multi-presentation packet ownership.
test-media-context:
    cargo test --locked --features media-encode --test media_session packet_context -- --test-threads=1

test-media-errors:
    cargo test --locked --features media-encode --test media_session native_decode_error -- --test-threads=1

# Validate the normal dependency graph in an export outside workspace patches.
media-context-sync destination:
    rsync -a --exclude .git --exclude .jj --exclude .workongoing --exclude target --exclude Cargo.lock ./ "{{destination}}/"

media-context-resolve:
    cargo update -p rav1d-safe
    cargo update --manifest-path fuzz/Cargo.toml -p rav1d-safe
    just resolve-downstream

qualify-media-context:
    cargo test --locked --features media-encode --test media_session -- --test-threads=1
    cargo test --locked --features media --lib media:: -- --test-threads=1
    cargo clippy --locked --features media-encode --lib --test media_session -- -D warnings
    cargo check --locked --manifest-path fuzz/Cargo.toml --bins
    just check-downstream
    just api-doc

# AV1 video sessions (zencodec-media): decoder + zenrav1e encoder tests.
test-media:
    cargo test --features media-encode --test media_session
    cargo test --features media-encode,zenav1-svt --test media_session
    cargo test --features media-encode --lib media::

# The 48-file lossless AV1 corpus (not committed; see
# docs/av1-media-corpus.pointer.md) through Av1VideoDecoder.
media-corpus dir="/mnt/v/input/zenavif/av1-media-corpus-2026-10-15":
    ZENAVIF_AV1_MEDIA_CORPUS={{dir}} cargo test --features _media-corpus --test media_corpus

# Compile the MP4 byte-window fuzzer without running a fuzz campaign.
check-mp4-fuzz:
    cargo check --locked --manifest-path zenmp4/fuzz/Cargo.toml --bins

# MP4 container contracts and timing regressions.
test-mp4:
    cargo test --locked -p zenmp4

qualify-mp4-timing:
    just test-mp4
    cargo clippy --locked -p zenmp4 --all-targets -- -D warnings
    RUSTDOCFLAGS="-D warnings" cargo doc --locked -p zenmp4 --no-deps

# zenmp4's demuxer against ffprobe on FFmpeg-written MP4s.
mp4-ffmpeg-oracle:
    zenmp4/scripts/ffmpeg-oracle.sh

# Differential check of the media sessions against FFmpeg (libdav1d, libaom).
media-ffmpeg-oracle work_dir="target/media-ffmpeg-oracle":
    scripts/media-ffmpeg-oracle.sh "{{work_dir}}"

# Run clippy with warnings as errors
clippy:
    cargo clippy --all-targets --all-features -- -D warnings

# Format code + regenerate the public-API surface snapshots (docs/public-api/).
# The snapshot runners live in standalone apidoc/ packages (one per crate), so
# they are never built or run by plain `cargo test` or any CI job.
# Package-scoped fmt: `--all` would also reformat the ../ravif and
# ../zenanalyze path-deps (sibling repos).
fmt:
    cargo fmt -p zenavif -p zenavif-parse -p zenavif-serialize -p zenmp4 -p zenravif
    cargo test --manifest-path apidoc/Cargo.toml
    cargo test --manifest-path zenavif-parse/apidoc/Cargo.toml
    cargo test --manifest-path zenavif-serialize/apidoc/Cargo.toml

# Regenerate the public-API surface snapshots only
api-doc:
    cargo test --manifest-path apidoc/Cargo.toml
    cargo test --manifest-path zenavif-parse/apidoc/Cargo.toml
    cargo test --manifest-path zenavif-serialize/apidoc/Cargo.toml

# Verify the committed snapshots are current
api-doc-check:
    ZEN_API_DOC=check cargo test --manifest-path apidoc/Cargo.toml
    ZEN_API_DOC=check cargo test --manifest-path zenavif-parse/apidoc/Cargo.toml
    ZEN_API_DOC=check cargo test --manifest-path zenavif-serialize/apidoc/Cargo.toml

# Format check (same package scoping as fmt)
fmt-check:
    cargo fmt --manifest-path zenmp4/fuzz/Cargo.toml -- --check
    cargo fmt -p zenavif -p zenavif-parse -p zenavif-serialize -p zenmp4 -p zenravif --check

# Build with encode feature
build-encode:
    cargo build --features encode

# Test with encode feature
test-encode:
    cargo test --features encode

# Clippy with encode features
clippy-all:
    cargo clippy --all-targets --features encode -- -D warnings

# Test feature permutations
feature-check:
    cargo test --features encode
    cargo test --features encode-threading

# Clippy for the workspace members
clippy-members:
    cargo clippy -p zenavif-parse --all-features --all-targets -- -D warnings
    cargo clippy -p zenavif-serialize --all-targets -- -D warnings

# Full CI check
ci: fmt-check clippy clippy-members test feature-check

# --- Publishing (workspace) ---
# Releases are per crate via crate-prefixed tags (zenavif-vX.Y.Z,
# zenavif-parse-vX.Y.Z, zenavif-serialize-vX.Y.Z) — release.yml routes the
# tag to `cargo publish -p <crate>`. These recipes are the local halves.
# NOTE: publishing zenavif itself is currently blocked on unpublished deps
# (zenravif 0.2.0, zenanalyze/zenpredict 0.2.0); members publish fine.

# Dry-run the whole workspace publish (dependency-ordered)
publish-dry:
    cargo publish --workspace --dry-run

# Publish every workspace crate in dependency order (cargo 1.90+).
# Run ONLY after: tests green locally, CI green on all platforms, tags +
# GitHub releases created (see CLAUDE.md release sequence).
publish-workspace:
    cargo publish --workspace

# Publish just the container crates
publish-members:
    cargo publish -p zenavif-parse -p zenavif-serialize

# --- Executable gates (docs/ENGINEERING_BASELINE.md section A) ---
# zenrav1e's halves (gate-identity A1, gate-recon A5) live in ../zenrav1e.

# Gate A3: encoded bytes are independent of thread count (and repeatable).
# Pinned synthetic cells incl. a 2.30 MP multi-tile image; threads
# {1,1,8,auto,auto} legs must be byte-identical. CI runs the --ci subset.
gate-determinism:
    cargo run --release --features encode-imazen,encode-threading --example gate_kit -- determinism

# Gate A2: cross-decoder conformance (the PALCONF protocol) on the pinned
# cell matrix: aomdec decodes every cell cleanly AND byte-agrees (raw planar
# md5) with rav1d-safe. Local-only. AOMDEC is REQUIRED — the caller decides
# the decoder here, never the script silently (dev box canonical:
# /home/lilith/work/aom/build_slow/aomdec). ZENRAV1E (sibling CLI) drives the
# palette/intraBC-armed leg; pass ZENRAV1E='' to skip that leg deliberately.
gate-conformance:
    AOMDEC="${AOMDEC:-$(command -v aomdec || echo /home/lilith/work/aom/build_slow/aomdec)}" \
    ZENRAV1E="${ZENRAV1E-{{justfile_directory()}}/../zenrav1e/target/release/rav1e}" \
    bash scripts/gates/gate_conformance.sh

# Gate A6: coarse perf floors — (bytes, ssim2, enc_ms) per ladder cell
# (s2/s6/s10 x 3 images x 3 qualities) against the machine-scoped envelope
# in benchmarks/gate_ladder_envelope.tsv. Local-only (timing). A de-tuning
# tripwire with generous tolerances, not a benchmark.
gate-ladder:
    cargo run --release --features encode-imazen,encode-threading --example gate_kit -- ladder

# Re-pin the ladder envelope after an INTENTIONAL ladder change (commit the
# TSV diff in the same commit as the change that moved it).
gate-ladder-pin:
    cargo run --release --features encode-imazen,encode-threading --example gate_kit -- ladder --pin

# Invariant: RD improves monotonically with encode TIME (no slower tier
# Pareto-dominated by a faster one). Envelope = benchmarks/gate_monotone_envelope.tsv
# lists KNOWN inversions; fails on any NEW one. Goal state: empty envelope.
gate-monotone:
    cargo run --release --features encode-imazen,encode-threading --example gate_kit -- monotone

# Re-pin after landing a content-gate that REMOVES inversions (the shrinking
# envelope IS the progress) or at the dep-bump flip. Commit the TSV diff.
gate-monotone-pin:
    cargo run --release --features encode-imazen,encode-threading --example gate_kit -- monotone --pin

# All zenavif-side gates (run before + after every refactor commit, per
# docs/ENGINEERING_BASELINE.md section E).
gates: gate-determinism gate-conformance gate-ladder gate-monotone

# Run example decode_avif with test image
decode-test:
    mkdir -p /mnt/v/output/zenavif/test
    cargo run --release --example decode_avif -- {{justfile_directory()}}/../../aom-decode/tests/test.avif /mnt/v/output/zenavif/test/test.png

# Profile decode-from-bytes heap allocations with heaptrack (needs heaptrack installed).
# Defaults to the committed kodim03_yuv420_8bpc.avif (768x512) decoded 8x; pass a path +
# iters to override. Inspect with: heaptrack_print /tmp/zenavif-ht.zst
heaptrack-decode *ARGS:
    cargo build -p zenavif --release --example heaptrack_decode
    rm -f /tmp/zenavif-ht.zst
    heaptrack --output /tmp/zenavif-ht ./target/release/examples/heaptrack_decode {{ARGS}}

# Cross-test i686 (32-bit x86)
test-i686:
    cross test --target i686-unknown-linux-gnu

# Cross-test armv7 (32-bit ARM)
test-armv7:
    cross test --target armv7-unknown-linux-gnueabihf

# Run all cross tests
test-cross: test-i686 test-armv7

# Clean build artifacts
clean:
    cargo clean

# Update dependencies
update:
    cargo update

# Check outdated dependencies
outdated:
    cargo outdated

# Download AVIF test vectors
download-vectors:
    bash scripts/download-avif-test-vectors.sh

# Run integration tests with test vectors
test-integration:
    cargo test --test integration_corpus -- --ignored --nocapture

# Encode-quality sweep. Pass extra flags after `--`, e.g.
#   just sweep -- --image /path/to/ref.png --speeds 1,2,4 --force-bottomup both
sweep *ARGS:
    cargo run --release --example encode_sweep --features encode-imazen,encode-threading -- {{ARGS}}

# Download vectors and run integration tests
test-all: download-vectors test-integration

# Build Docker image for libavif reference generation
docker-build:
    docker build -f Dockerfile.references -t zenavif-references .

# Generate libavif reference images using Docker
generate-references: download-vectors
    @if [ ! -d tests/zenavif-references/.git ]; then \
        echo "Error: tests/zenavif-references repo not found"; \
        echo "Clone it with: git clone <url> tests/zenavif-references"; \
        exit 1; \
    fi
    docker run --rm \
        -v {{justfile_directory()}}/tests/vectors:/vectors:ro \
        -v {{justfile_directory()}}/tests/zenavif-references:/references \
        zenavif-references

# Run pixel verification tests (requires references)
test-pixels:
    cargo test --test pixel_verification -- --ignored --nocapture verify_against_libavif

# Full pixel verification: generate references and test
verify-pixels: generate-references test-pixels

# --- link-u/avif-sample-images corpus (reproduces rav1d-safe#1) ---

# Download link-u/avif-sample-images test corpus
download-linku:
    bash scripts/download-linku-samples.sh

# Generate libavif reference PNGs for link-u corpus via Docker
generate-linku-references: download-linku docker-build
    mkdir -p tests/linku-references
    docker run --rm \
        -v {{justfile_directory()}}/tests/vectors/link-u:/vectors:ro \
        -v {{justfile_directory()}}/tests/linku-references:/references \
        -e VECTORS_DIR=/vectors \
        -e REFERENCES_DIR=/references \
        --entrypoint /usr/local/bin/generate-linku-references.sh \
        zenavif-references

# Decode all link-u samples (no reference comparison, catches panics)
test-linku-decode: download-linku
    cargo test --test linku_corpus -- --ignored --nocapture linku_decode_all

# Compare link-u decode output against libavif references
test-linku: download-linku
    cargo test --test linku_corpus -- --ignored --nocapture linku_pixel_parity

# Full link-u pipeline: download, generate references, compare
verify-linku: generate-linku-references test-linku

# Native runtime-SIMD comparisons; full output retained under ~/tmp.
arm-tiers-macos bench="tier_isolation":
    mkdir -p "$HOME/tmp"
    CARGO_BUILD_JOBS=4 RAYON_NUM_THREADS=4 OMP_NUM_THREADS=4 TMPDIR="$HOME/tmp" nice -n 19 cargo bench -p zenavif --features _dev --bench '{{bench}}' -- --cpu-policy=unrestricted --format=llm > "$HOME/tmp/zenavif-{{bench}}.log" 2>&1

arm-encode-integration-macos:
    mkdir -p "$HOME/tmp"
    CARGO_BUILD_JOBS=4 RAYON_NUM_THREADS=4 OMP_NUM_THREADS=4 RUST_TEST_THREADS=4 TMPDIR="$HOME/tmp" nice -n 19 cargo test --locked -p zenavif --features zenav1-aom,zenav1-aom-encode,encode-imazen,encode-mono --test aom_encode_backend --test encode_contracts --test encode_roundtrip --test identity_roundtrip --test mono_encode_roundtrip > "$HOME/tmp/zenavif-encode-integration.log" 2>&1

# Exact film-grain decode parity; caller supplies the corpus fixture explicitly.
arm-filmgrain-parity fixture iters="3":
    cargo run -p zenavif --example heaptrack_decode -- {{fixture}} {{iters}} --verify-threads

# Inventory's container contract is shared across AV1 backends.
metadata-check:
    cargo test -p zenavif --features inventory --test inventory --test inventory_cases --test inventory_feature --test fuzz_regression
    cargo clippy -p zenavif --features inventory --lib --tests -- -D warnings
    cargo check -p zenavif --no-default-features
    cargo test -p zenavif --test inventory_feature

metadata-backends:
    cargo test -p zenavif --features inventory,zenav1-aom,zenav1-aom-encode,zenav1-svt,encode-imazen --test inventory --test inventory_cases --test product_aom_backend --test metadata_roundtrip -- --test-threads=4

inventory-oracle:
    AVIF_INVENTORY_CORPUS="${AVIF_INVENTORY_CORPUS:-$HOME/work/codec-corpus/avif-conformance}" INVENTORY_ORACLE_EXIFTOOL="$(command -v exiftool)" cargo test -p zenavif --features inventory --test inventory -- --nocapture

metadata-portability:
    CARGO_TARGET_I686_UNKNOWN_LINUX_GNU_RUNNER=env cargo test -p zenavif --features inventory --target i686-unknown-linux-gnu --test inventory --test inventory_cases --test inventory_feature --test fuzz_regression
    cargo check --manifest-path fuzz/Cargo.toml --bin inventory
    just api-doc

metadata-api-check current_features="inventory,encode" baseline_features="encode":
    #!/usr/bin/env bash
    set -euo pipefail
    api_current_features={{quote(current_features)}}
    api_baseline_features={{quote(baseline_features)}}
    api_baseline=$(cargo read zenavif==0.1.6 --path-only)
    api_target="${CARGO_TARGET_DIR:-$PWD/target}"
    RUSTC_BOOTSTRAP=1 cargo rustdoc --locked -p zenavif --lib --features "$api_current_features" -- -Zunstable-options --output-format json
    RUSTC_BOOTSTRAP=1 cargo rustdoc --manifest-path "$api_baseline/Cargo.toml" --target-dir "$api_target/published-api/0.1.6" --lib --features "$api_baseline_features" -- -Zunstable-options --output-format json
    cargo semver-checks check-release -p zenavif --current-rustdoc "$api_target/doc/zenavif.json" --baseline-rustdoc "$api_target/published-api/0.1.6/doc/zenavif.json" --release-type patch

metadata-api-validation:
    cargo check --manifest-path fuzz/Cargo.toml --bin inventory
    just api-doc
    just metadata-api-check

metadata-backend-color:
    cargo test -p zenavif --features inventory,zenav1-aom,zenav1-aom-encode,zenav1-svt,encode-imazen --test metadata_roundtrip --test gainmap_encode across_all_av1_backends -- --test-threads=1

metadata-backend-gainmap-check:
    cargo test -p zenavif --features inventory,zenav1-aom,zenav1-aom-encode,zenav1-svt,encode-imazen --test gainmap_encode --test metadata_roundtrip --test validation --test animation_encode_metadata -- --test-threads=1
    cargo clippy -p zenavif --features inventory,zenav1-aom,zenav1-aom-encode,zenav1-svt,encode-imazen --lib --test gainmap_encode --test metadata_roundtrip -- -D warnings

metadata-backend-gainmap-oracle:
    #!/usr/bin/env bash
    set -euo pipefail
    output="$HOME/tmp/zenmeta-avif-gainmap-oracle"
    AVIF_METADATA_OUTPUT="$output" cargo test -p zenavif --features inventory,zenav1-aom,zenav1-aom-encode,zenav1-svt,encode-imazen --test gainmap_encode gain_map_metadata_across_all_av1_backends -- --test-threads=1
    for backend in Zenravif Zenav1Svt Zenav1Aom; do
        heif-info "$output/$backend.avif"
        heif-convert "$output/$backend.avif" "$output/$backend.png"
        exiftool -validate -warning -error "$output/$backend.avif"
    done

metadata-shared-icc-check:
    cargo test -p zenavif-serialize
    just metadata-backend-gainmap-check
    just metadata-backend-gainmap-oracle

metadata-git-deps-check:
    cargo check --lib --no-default-features

metadata-animation-integration-check:
    cargo test -p zenavif --features inventory,zenav1-aom,zenav1-aom-encode,zenav1-svt,encode-imazen --test animation_decoded_color --test animation_encode_admission --test animation_exact_timing --test bit_depth_request --test animation_dual_colr -- --test-threads=1
    just metadata-shared-icc-check

# Preserve native-depth routing and exercise the optional SVT adapter.
metadata-backend-routing-check:
    cargo test -p zenavif --features inventory,zenav1-aom,zenav1-aom-encode,zenav1-svt,encode-imazen --test svt_rs_backend --test codec_hdr_units -- --test-threads=1
    cargo test -p zenavif --features inventory,zenav1-aom,zenav1-aom-encode,zenav1-svt,encode-imazen --test backend_router -- --test-threads=1

metadata-svt-final-check:
    just metadata-backend-gainmap-check
    just metadata-animation-integration-check
    cargo test -p zenavif --features inventory,zenav1-aom,zenav1-aom-encode,zenav1-svt,encode-imazen --test svt_rs_backend --test codec_hdr_units -- --test-threads=1

# Shared exact/reported animation timing and rejected-frame atomicity.
animation-contract-check:
    cargo test -p zenavif --features encode-imazen,zenav1-svt --test animation_encode_admission --test animation_encode_timing -- --test-threads=1
    cargo clippy -p zenavif --features encode-imazen,zenav1-svt --lib -- -D warnings

# Quantify the AV1 lookahead/queue contract without changing admission policy.
audit-media-queue:
    cargo run --locked --manifest-path dev/downstream-probe/Cargo.toml --features queue-audit --bin queue_audit

# Feature combinations exercised by the landing review.
clippy-review-backends:
    cargo clippy --locked --features inventory,zenav1-aom,zenav1-aom-encode,encode,encode-imazen,zenav1-svt,target-quality,encode-mono --all-targets -- -D warnings

clippy-review-diffmap:
    cargo clippy --locked --features two-pass-butteraugli,two-pass-zensim,auto-tune,encode-mono --all-targets -- -D warnings

clippy-review-expert:
    cargo clippy --locked --features __expert,encode,encode-imazen,zenav1-svt,zenav1-aom,zenav1-aom-encode --all-targets -- -D warnings

check-downstream:
    cargo run --locked --manifest-path dev/downstream-probe/Cargo.toml

# Refresh only the standalone probe's graph after a native dependency pin moves.
resolve-downstream:
    cargo metadata --manifest-path dev/downstream-probe/Cargo.toml --format-version 1 > /dev/null

# Lint the optional queue admission probe with the same warning policy.
clippy-media-queue:
    cargo clippy --locked --manifest-path dev/downstream-probe/Cargo.toml --features queue-audit --bin queue_audit -- -D warnings

# Watch CI for a chosen branch without changing its head.
ci-status branch="main":
    @gh run list --repo imazen/zenavif --branch {{quote(branch)}} --limit 6

ci-run id:
    @gh run view {{quote(id)}} --repo imazen/zenavif --json status,conclusion,headSha,url,jobs --jq '{status,conclusion,headSha,url,remaining:[.jobs[]|select(.conclusion!="success")|{name,status,conclusion,databaseId,current:[.steps[]|select(.status=="in_progress")|.name]}]}'

fmt-media-queue:
    rustfmt --edition 2024 --check dev/downstream-probe/src/bin/queue_audit.rs

# Refuse dimensions the MP4 fixed-point track header cannot represent.
test-mp4-display-bounds:
    cargo test --locked -p zenmp4 mux_display_dimensions

# Focused MP4 member gate, including its integration tests.
verify-mp4:
    cargo test --locked -p zenmp4
    cargo clippy --locked -p zenmp4 --all-targets -- -D warnings
    cargo fmt -p zenmp4 --check

# Movie-header duration rounding and numeric boundaries.
test-mp4-movie-clock:
    cargo test --locked -p zenmp4 --no-fail-fast movie_clock

# Validate stable compatibility while tool builds select the current SIMD beta.
beta-cohort-check:
    cargo fmt --check
    cargo clippy --locked --lib -- -D warnings
    cargo test --locked --lib

# Native controls for coordinated serializer dependency changes.
serializer-consumer-check:
    cargo test --locked -p zenavif --features encode-imazen --test encode_contracts --test animation_encode_admission --test animation_encode_timing -- --test-threads=1
    cargo clippy --locked -p zenavif --features encode-imazen --lib -- -D warnings

# Stored representation is independent of the compatibility baking default.
checked-orientation:
    cargo test --locked -p zenavif --features encode-imazen --test orientation_bake
    cargo clippy --locked -p zenavif --features encode-imazen --lib --test orientation_bake -- -D warnings

# Sibling convergence. Runtime commands keep all failures and their exit code:
# compare observed failures with untouched main; see CLAUDE.md's Known Bugs.
# Fixture submodules/tests/vectors must be provisioned. External media-corpus
# and unsafe-asm remain selected by their existing dedicated CI jobs.
sibling-runtime-default:
    cargo test --workspace --lib --tests --no-fail-fast -- --test-threads=4

sibling-runtime-production:
    cargo test --workspace --lib --tests --no-fail-fast --features encode,inventory,media-encode,two-pass-butteraugli,two-pass-zensim,auto-tune,encode-mono -- --test-threads=4

sibling-runtime-backends:
    cargo test --lib --tests --no-fail-fast --features inventory,zenav1-aom,zenav1-aom-encode,encode,encode-imazen,zenav1-svt,target-quality,encode-mono -- --test-threads=4

sibling-cohort-lint:
    cargo clippy --workspace --all-targets --features encode,inventory,media-encode,two-pass-butteraugli,two-pass-zensim,auto-tune,encode-mono -- -D warnings

sibling-doc-check:
    cargo test --workspace --doc
    cargo test --workspace --doc --features encode,inventory,media-encode,two-pass-butteraugli,two-pass-zensim,auto-tune,encode-mono

sibling-standalone-check:
    cargo fmt -p zenavif -p zenavif-parse -p zenavif-serialize -p zenmp4 -p zenravif --check
    cargo check --manifest-path fuzz/Cargo.toml --bins
    cargo check --manifest-path zenavif-parse/fuzz/Cargo.toml --bins
    cargo check --manifest-path zenmp4/fuzz/Cargo.toml --bins
    cargo check --manifest-path dev/downstream-probe/Cargo.toml --all-targets --features queue-audit

# The named B profile now emits 720 slots; the legacy refusal fixture remains 372.
sibling-legacy-fixture-check:
    cargo test --features two-pass-zensim --lib zensim_c::tests::c_rejects_a_v1_vector -- --exact

# Decoder drops malformed EXIF while parser errors and other sidecars remain visible.
animation-sidecars-check:
    cargo test --locked --test animation_sidecars
    cargo test --locked --features zenav1-aom --test animation_sidecars
    cargo clippy --locked --test animation_sidecars -- -D warnings

# Upstream YUV remains available to independent test oracles, never shipped code.
check-no-runtime-yuv:
    #!/usr/bin/env bash
    set -euo pipefail
    dependencies=$(cargo tree --locked -p zenavif --all-features --target all --edges normal,build --prefix none)
    if printf '%s\n' "$dependencies" | rg '^yuv v'; then
        echo 'upstream yuv must not appear in the normal/build dependency graph' >&2
        exit 1
    fi
    echo 'normal/build dependency graph excludes upstream yuv (all features and targets)'


# Adopted revision-7 A score identity plus existing convergence/failure contracts.
target-quality-a-check:
    cargo clippy --locked --features target-quality --lib --test target_quality -- -D warnings
    cargo test --locked --features target-quality --test target_quality -- --test-threads=1


# Independent read of both full target outputs; caller supplies a fresh directory.
target-quality-a-oracle out:
    mkdir {{quote(out)}}
    TARGET_QUALITY_ORACLE_OUT={{quote(out)}} cargo test --locked --features target-quality --test target_quality revision7_a -- --test-threads=1
    avifdec --codec aom --info {{quote(out)}}/rgb8.avif
    avifdec --codec aom --info {{quote(out)}}/rgb16.avif

# Execute the production cancellation bridge without host-thread support.
# Requires wasm32-wasip1 and Wasmtime (override WASMTIME if it is not on PATH).
wasm-cancel-check:
    CARGO_TARGET_DIR="{{justfile_directory()}}/target" cargo build --locked --release --manifest-path dev/wasm-cancel-probe/Cargo.toml --target wasm32-wasip1
    "${WASMTIME:-wasmtime}" "{{justfile_directory()}}/target/wasm32-wasip1/release/zenavif-wasm-cancel-probe.wasm"
