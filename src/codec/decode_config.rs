//! [`AvifDecoderConfig`] — the [`zencodec::decode::DecoderConfig`] adapter: the
//! inherent builders, the `decode_into_*` convenience methods with their row
//! walkers, and the supported-descriptor / capability statics.

use crate::pixel::PixelBufExt as _;
use std::borrow::Cow;

use rgb::{Rgb, Rgba};
use whereat::At;
use zencodec::decode::DecodeOutput;
use zencodec::{CodecError, ImageFormat, ImageInfo, ResourceLimits};
use zenpixels::{PixelBuf, PixelFormat};

use super::decode_job::AvifDecodeJob;

/// AVIF decoder configuration implementing [`zencodec::decode::DecoderConfig`].
#[derive(Clone, Debug)]
pub struct AvifDecoderConfig {
    pub(super) inner: crate::DecoderConfig,
    /// Resource limits carried onto jobs created by [`DecoderConfig::job`].
    pub(super) limits: ResourceLimits,
    /// When true, gain map and depth map data will be attached to
    /// `DecodeOutput` extras. Default: false.
    extract_gain_map: bool,
    /// How to handle the image's stored orientation (`irot`/`imir`).
    ///
    /// Default: [`OrientationHint::Preserve`](zencodec::OrientationHint::Preserve)
    /// — the decoder does **not** bake the orientation into the pixels: decode
    /// returns pixels in stored orientation and [`ImageInfo`] reports the
    /// stored dims + the intrinsic [`Orientation`](zencodec::Orientation) tag.
    /// With [`Correct`](zencodec::OrientationHint::Correct) the decoder applies
    /// the orientation and reports display dimensions with
    /// [`Orientation::Identity`](zencodec::Orientation::Identity).
    ///
    /// Set via [`with_orientation`](Self::with_orientation) or
    /// [`DecodeJob::with_orientation`](zencodec::decode::DecodeJob::with_orientation).
    pub(super) orientation: zencodec::OrientationHint,
}

impl AvifDecoderConfig {
    /// Create a default AVIF decoder config.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: crate::DecoderConfig::new(),
            limits: ResourceLimits::none(),
            extract_gain_map: false,
            orientation: zencodec::OrientationHint::Preserve,
        }
    }

    /// Set how the decoder handles the image's stored orientation
    /// (`irot`/`imir`). See [`zencodec::OrientationHint`] for semantics.
    /// Default [`OrientationHint::Preserve`](zencodec::OrientationHint::Preserve).
    #[must_use]
    pub fn with_orientation(mut self, hint: zencodec::OrientationHint) -> Self {
        self.orientation = hint;
        self
    }

    /// Set resource limits.
    #[must_use]
    pub fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        if let Some(max_pixels) = limits.max_pixels {
            self.inner = self
                .inner
                .frame_size_limit(max_pixels.min(u32::MAX as u64) as u32);
        }
        if let Some(max_w) = limits.max_width
            && let Some(max_h) = limits.max_height
        {
            let max = max_w as u64 * max_h as u64;
            self.inner = self.inner.frame_size_limit(max.min(u32::MAX as u64) as u32);
        }
        self
    }

    /// Access the underlying [`crate::DecoderConfig`].
    /// Set the number of decode threads (0 = auto).
    #[must_use]
    pub fn with_threads(mut self, threads: u32) -> Self {
        self.inner = self.inner.threads(threads);
        self
    }

    /// Apply film grain synthesis during decode.
    #[must_use]
    pub fn with_film_grain(mut self, apply: bool) -> Self {
        self.inner = self.inner.apply_grain(apply);
        self
    }

    /// Enable or disable applying the container's `clap` (clean aperture) crop.
    ///
    /// Default: `true`.
    #[must_use]
    pub fn with_apply_clean_aperture(mut self, apply: bool) -> Self {
        self.inner = self.inner.apply_clean_aperture(apply);
        self
    }

    /// Enable extraction of gain map and depth map data into `DecodeOutput`
    /// extras.
    ///
    /// When enabled, decode output includes both the encoded
    /// [`GainMapSource`](zencodec::gainmap::GainMapSource) and the
    /// [`DecodedGainMap`](zencodec::gainmap::DecodedGainMap).
    /// Depth maps (when available) are attached as
    /// [`AvifDepthMap`](crate::AvifDepthMap). Default: **false**.
    ///
    /// `ImageInfo` metadata (`supplements`, `GainMapPresence`) is always
    /// populated from container probe data regardless of this flag.
    #[must_use]
    pub fn with_extract_gain_map(mut self, extract: bool) -> Self {
        self.extract_gain_map = extract;
        self
    }

    /// Access the underlying [`crate::DecoderConfig`].
    #[must_use]
    pub fn inner(&self) -> &crate::DecoderConfig {
        &self.inner
    }

    /// Mutable access to the underlying [`crate::DecoderConfig`].
    pub fn inner_mut(&mut self) -> &mut crate::DecoderConfig {
        &mut self.inner
    }

    /// Convenience: decode image with this config.
    pub fn decode(&self, data: &[u8]) -> Result<DecodeOutput, At<CodecError>> {
        use zencodec::decode::{Decode as _, DecodeJob as _, DecoderConfig as _};
        self.clone()
            .job()
            .decoder(Cow::Borrowed(data), &[])?
            .decode()
    }

    /// Convenience: probe image header with this config.
    pub fn probe_header(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        use zencodec::decode::{DecodeJob as _, DecoderConfig as _};
        self.clone().job().probe(data)
    }

    /// Convenience: probe full image metadata (may be expensive).
    pub fn probe_full(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        use zencodec::decode::{DecodeJob as _, DecoderConfig as _};
        self.clone().job().probe_full(data)
    }

    /// Convenience: decode into a pre-allocated RGB8 buffer.
    pub fn decode_into_rgb8(
        &self,
        data: &[u8],
        mut dst: imgref::ImgRefMut<'_, Rgb<u8>>,
    ) -> Result<ImageInfo, At<CodecError>> {
        let output = self.decode(data)?;
        let info = output.info().clone();
        map_rgb8_rows(&output.into_buffer(), &mut dst, |s, d| {
            d.copy_from_slice(s);
        })
        .map_err(zencodec::CodecError::of)?;
        Ok(info)
    }

    /// Convenience: decode into a pre-allocated RGBA8 buffer.
    pub fn decode_into_rgba8(
        &self,
        data: &[u8],
        mut dst: imgref::ImgRefMut<'_, Rgba<u8>>,
    ) -> Result<ImageInfo, At<CodecError>> {
        let output = self.decode(data)?;
        let info = output.info().clone();
        map_rgba8_rows(&output.into_buffer(), &mut dst, |s, d| {
            d.copy_from_slice(s);
        })
        .map_err(zencodec::CodecError::of)?;
        Ok(info)
    }

    /// Convenience: decode into a pre-allocated RGB f32 buffer.
    pub fn decode_into_rgb_f32(
        &self,
        data: &[u8],
        mut dst: imgref::ImgRefMut<'_, Rgb<f32>>,
    ) -> Result<ImageInfo, At<CodecError>> {
        use linear_srgb::default::srgb_u8_to_linear;
        let output = self.decode(data)?;
        let info = output.info().clone();
        map_rgb8_rows(&output.into_buffer(), &mut dst, |s, d| {
            for (px, out) in s.iter().zip(d.iter_mut()) {
                *out = Rgb {
                    r: srgb_u8_to_linear(px.r),
                    g: srgb_u8_to_linear(px.g),
                    b: srgb_u8_to_linear(px.b),
                };
            }
        })
        .map_err(zencodec::CodecError::of)?;
        Ok(info)
    }

    /// Convenience: decode into a pre-allocated RGBA f32 buffer.
    pub fn decode_into_rgba_f32(
        &self,
        data: &[u8],
        mut dst: imgref::ImgRefMut<'_, Rgba<f32>>,
    ) -> Result<ImageInfo, At<CodecError>> {
        use linear_srgb::default::srgb_u8_to_linear;
        let output = self.decode(data)?;
        let info = output.info().clone();
        map_rgba8_rows(&output.into_buffer(), &mut dst, |s, d| {
            for (px, out) in s.iter().zip(d.iter_mut()) {
                *out = Rgba {
                    r: srgb_u8_to_linear(px.r),
                    g: srgb_u8_to_linear(px.g),
                    b: srgb_u8_to_linear(px.b),
                    a: px.a as f32 / 255.0,
                };
            }
        })
        .map_err(zencodec::CodecError::of)?;
        Ok(info)
    }

    /// Convenience: decode into a pre-allocated Gray f32 buffer.
    pub fn decode_into_gray_f32(
        &self,
        data: &[u8],
        mut dst: imgref::ImgRefMut<'_, rgb::Gray<f32>>,
    ) -> Result<ImageInfo, At<CodecError>> {
        use linear_srgb::default::srgb_u8_to_linear;
        let output = self.decode(data)?;
        let info = output.info().clone();
        // BT.709 luma coefficients in linear light
        let (kr, kb) =
            crate::yuv_convert::matrix_coefficients(crate::yuv_convert::YuvMatrix::Bt709);
        let kg = 1.0 - kr - kb;
        map_rgb8_rows(&output.into_buffer(), &mut dst, |s, d| {
            for (px, out) in s.iter().zip(d.iter_mut()) {
                let r = srgb_u8_to_linear(px.r);
                let g = srgb_u8_to_linear(px.g);
                let b = srgb_u8_to_linear(px.b);
                *out = rgb::Gray(kr * r + kg * g + kb * b);
            }
        })
        .map_err(zencodec::CodecError::of)?;
        Ok(info)
    }
}

/// The typed refusal the `decode_into_*` walkers return when the conversion
/// library has no plan from the decoded buffer to the caller's 8-bit target.
///
/// zenavif#39, second surface: these walkers used the infallible
/// `to_rgb8()` / `to_rgba8()`, which `expect` on
/// `RowConverter::new(..)`. The descriptor they convert *from* is derived from
/// the file's CICP, so an HDR (PQ/HLG) AVIF made every one of the five
/// `decode_into_*` entry points unwind the caller's thread — with no
/// `preferred` list involved, so unlike the negotiation path there was no way
/// for a caller to steer around it. Unlike negotiation there is also no
/// fallthrough available here: the destination buffer is concretely
/// `Rgb<u8>` / `Rgba<u8>`, so the honest answer is a typed error.
const NO_SDR_PLAN: &str = "cannot convert this image's colour encoding to 8-bit sRGB without a \
                           tone-mapping decision (HDR source); decode to the native format and \
                           tone-map with a CMS instead";

/// Borrow a decoded buffer as `ImgRef<Rgb<u8>>`, converting only when it isn't
/// already RGB8 sRGB — this skips the redundant identity convert + full-image
/// allocation an unconditional `to_rgb8()` would do. Rows are walked in
/// O(height) (the prior `nth(y)` per-row lookup was O(height²)). `f` writes
/// each output row over the overlapping `min(width)`×`min(height)` region.
fn map_rgb8_rows<D>(
    buffer: &PixelBuf,
    dst: &mut imgref::ImgRefMut<'_, D>,
    mut f: impl FnMut(&[Rgb<u8>], &mut [D]),
) -> Result<(), At<crate::Error>> {
    let converted;
    // The borrow-free fast path needs BOTH an exact descriptor match and a
    // stride that is a whole number of pixels (`try_as_imgref`'s second
    // condition). An odd-stride RGB8 buffer satisfies the first and not the
    // second, so fall back to the owning conversion instead of panicking.
    let src = if let Some(view) = buffer
        .try_as_imgref::<Rgb<u8>>()
        .filter(|_| *buffer.format() == PixelFormat::RGB8_SRGB)
    {
        view
    } else {
        converted = buffer
            .convert_to(PixelFormat::RGB8_SRGB)
            .map_err(|_| whereat::at!(crate::Error::Unsupported(NO_SDR_PLAN)))?;
        converted
            .try_as_imgref::<Rgb<u8>>()
            .ok_or_else(|| whereat::at!(crate::Error::Unsupported(NO_SDR_PLAN)))?
    };
    let w = dst.width().min(src.width());
    let h = dst.height().min(src.height());
    for (src_row, dst_row) in src.rows().zip(dst.rows_mut()).take(h) {
        f(&src_row[..w], &mut dst_row[..w]);
    }
    Ok(())
}

/// Like [`map_rgb8_rows`] but views the buffer as RGBA8 (preserving alpha).
fn map_rgba8_rows<D>(
    buffer: &PixelBuf,
    dst: &mut imgref::ImgRefMut<'_, D>,
    mut f: impl FnMut(&[Rgba<u8>], &mut [D]),
) -> Result<(), At<crate::Error>> {
    let converted;
    // Same fast-path/fallback split as `map_rgb8_rows` — see the note there.
    let src = if let Some(view) = buffer
        .try_as_imgref::<Rgba<u8>>()
        .filter(|_| *buffer.format() == PixelFormat::RGBA8_SRGB)
    {
        view
    } else {
        converted = buffer
            .convert_to(PixelFormat::RGBA8_SRGB)
            .map_err(|_| whereat::at!(crate::Error::Unsupported(NO_SDR_PLAN)))?;
        converted
            .try_as_imgref::<Rgba<u8>>()
            .ok_or_else(|| whereat::at!(crate::Error::Unsupported(NO_SDR_PLAN)))?
    };
    let w = dst.width().min(src.width());
    let h = dst.height().min(src.height());
    for (src_row, dst_row) in src.rows().zip(dst.rows_mut()).take(h) {
        f(&src_row[..w], &mut dst_row[..w]);
    }
    Ok(())
}

impl Default for AvifDecoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

static DECODE_DESCRIPTORS: &[PixelFormat] = &[
    PixelFormat::RGB8_SRGB,
    PixelFormat::RGBA8_SRGB,
    PixelFormat::RGB16_SRGB,
    PixelFormat::RGBA16_SRGB,
    PixelFormat::GRAY8_SRGB,
    PixelFormat::GRAY16_SRGB,
];

static AVIF_DECODE_CAPABILITIES: zencodec::decode::DecodeCapabilities =
    zencodec::decode::DecodeCapabilities::new()
        .with_incremental(true)
        .with_seekable(true)
        .with_icc(true)
        .with_exif(true)
        .with_xmp(true)
        .with_cicp(true)
        .with_stop(true)
        .with_animation(true)
        .with_cheap_probe(true)
        .with_streaming(true)
        .with_hdr(true)
        .with_gain_map(true)
        .with_reconstructs_hdr(true)
        .with_inventory(cfg!(feature = "inventory"))
        .with_native_gray(true)
        .with_native_16bit(true)
        .with_native_alpha(true)
        .with_enforces_max_pixels(true)
        .with_enforces_max_memory(true)
        .with_enforces_max_input_bytes(true)
        .with_threads_supported_range(1, 256);

impl zencodec::decode::DecoderConfig for AvifDecoderConfig {
    type Error = At<CodecError>;
    type Job<'a> = AvifDecodeJob;

    fn formats() -> &'static [ImageFormat] {
        &[ImageFormat::Avif]
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        DECODE_DESCRIPTORS
    }

    fn capabilities() -> &'static zencodec::decode::DecodeCapabilities {
        &AVIF_DECODE_CAPABILITIES
    }

    /// Core-adjusted resource estimate via zencodec's unified `estimate` API.
    ///
    /// Mirrors [`estimate_encode_resources`](zencodec::encode::EncoderConfig::estimate_encode_resources):
    /// delegates to the crate's calibrated [`crate::heuristics::estimate_decode`]
    /// (peak memory / time, keyed on the decoded output bytes-per-pixel) and maps
    /// the local [`crate::heuristics::ThreadingInfo`] onto the shared
    /// [`zencodec::estimate::ThreadingInformation`] only here at the boundary, so
    /// the local heuristics stay decoupled from the optional `zencodec`
    /// dependency.
    ///
    /// The estimate covers the *whole* decode: the AV1 frame/tile working set
    /// (owned by `rav1d-safe`) plus zenavif's own RGB(A) output buffer. AVIF
    /// decode is only partly parallel (tile decode parallelises; the YUV→RGB
    /// conversion does not), so the [`zencodec::estimate::ThreadingInformation`] knee is
    /// conservative — see [`crate::heuristics::decode_threading_info`].
    fn estimate_decode_resources(
        &self,
        image: &zencodec::estimate::ImageCharacteristics,
        compute: &zencodec::estimate::ComputeEnvironment,
    ) -> zencodec::estimate::ResourceEstimate {
        use zencodec::estimate::{ResourceEstimate, ThreadingInformation};
        // rav1d-safe accepts up to 256 explicit threads and clamps automatic
        // thread selection to the same cap.
        const NATIVE_THREAD_CAP: usize = 256;
        // Include per-worker task context scratch, thread stack, and resident
        // allocator pages in the conservative upper bound.
        const WORKER_BYTES: u64 = 512 * 1024;

        let bpp = image.pixel_format().layout().bytes_per_pixel() as u8;
        let lti = crate::heuristics::decode_threading_info(image.pixels());
        let ti = if lti.parallel {
            ThreadingInformation::parallel(lti.max_useful_threads)
        } else {
            ThreadingInformation::SERIAL
        };
        let base = match crate::heuristics::estimate_decode(image.width(), image.height(), bpp) {
            Some(e) => ResourceEstimate::new(e.peak_memory_bytes, e.time_ms as u64)
                .with_threading(ti)
                .at_cores(compute.cores()),
            None => ResourceEstimate::conservative(image).at_cores(compute.cores()),
        };
        let workers = if cfg!(target_family = "wasm") {
            1
        } else if self.inner.threads > 0 {
            (self.inner.threads as usize).clamp(1, NATIVE_THREAD_CAP)
        } else {
            compute.cores().clamp(1, NATIVE_THREAD_CAP)
        };
        // Hold native and converted canvases during packing or clean-aperture
        // cropping. An auxiliary alpha item can leave a second native working
        // set live while the color item and composite output are still resident.
        let canvas_copies = image.uncompressed_frame_bytes().saturating_mul(2);
        let alpha_work = if image.pixel_format().layout().order().has_alpha_slot() {
            image.pixels().saturating_mul(24)
        } else {
            0
        };
        let bound = base
            .peak_memory_bytes_max()
            .unwrap_or_else(|| {
                base.peak_memory_bytes_est()
                    .unwrap_or_else(|| image.uncompressed_frame_bytes())
            })
            .saturating_add(WORKER_BYTES.saturating_mul(workers as u64))
            .saturating_add(canvas_copies)
            .saturating_add(alpha_work);
        base.with_peak_memory_bytes_max(bound)
    }

    fn job<'a>(self) -> Self::Job<'a> {
        let extract_gain_map = self.extract_gain_map;
        let orientation = self.orientation;
        let limits = self.limits;
        AvifDecodeJob {
            config: self,
            pulse: None,
            limits,
            start_frame_index: 0,
            crop_hint: None,
            policy: None,
            extract_gain_map,
            gain_map_render: zencodec::decode::GainMapRender::default(),
            orientation,
        }
    }
}

#[cfg(test)]
mod tests {
    /// `AllocPreference` must not change decoded pixels: decoding the same
    /// AVIF under `Fallible` (the `try_reserve` path), `Infallible` (the
    /// `vec!` path), and the default (`CodecDefault`) must produce
    /// byte-identical output. Uses a real 8-bit 4:2:0 photo fixture, which
    /// exercises the big full-image RGB output buffer + the per-row scratch.
    mod alloc_pref_decode {
        use super::super::{AvifDecoderConfig, DecodeOutput};
        use alloc::borrow::Cow;
        use whereat::At;
        use zencodec::decode::{Decode as _, DecodeJob as _, DecoderConfig as _};
        use zencodec::resources::AllocPreference;
        use zencodec::{CodecError, ResourceLimits};

        extern crate alloc;

        /// A real, committed 8-bit 4:2:0 AVIF (kodim03). The default-features
        /// (decode-only) build can decode it without the `encode` feature.
        const KODIM03: &[u8] =
            include_bytes!("../../tests/vectors/libavif/kodim03_yuv420_8bpc.avif");

        fn decode_bytes(
            encoded: &[u8],
            pref: Option<AllocPreference>,
        ) -> Result<Vec<u8>, At<CodecError>> {
            let job = AvifDecoderConfig::new().job();
            let job = match pref {
                Some(p) => {
                    job.with_limits(ResourceLimits::none().with_prefer_fallible_allocations(p))
                }
                None => job,
            };
            let out: DecodeOutput = job.decoder(Cow::Borrowed(encoded), &[])?.decode()?;
            Ok(out.into_buffer().into_vec::<u8>().unwrap())
        }

        #[test]
        fn fallible_alloc_decode_matches_default() {
            let default = decode_bytes(KODIM03, None).expect("default decode");
            let fallible =
                decode_bytes(KODIM03, Some(AllocPreference::Fallible)).expect("fallible decode");
            let infallible = decode_bytes(KODIM03, Some(AllocPreference::Infallible))
                .expect("infallible decode");
            assert!(!default.is_empty(), "decode produced no pixels");
            assert_eq!(
                default, fallible,
                "Fallible decode must be byte-identical to the default decode"
            );
            assert_eq!(
                default, infallible,
                "Infallible decode must be byte-identical to the default decode"
            );
        }
    }

    /// `AvifDecoderConfig::with_limits` must lower a caller's pixel /
    /// dimension caps into the native `frame_size_limit` so an untrusted
    /// decode is bounded at the CONFIG level, not just per job.
    ///
    /// Measured cold in every feature combo (src/codec/decode_config.rs:60-73,
    /// 14 lines; cargo-llvm-cov 2026-08-11, docs/TEST_COVERAGE.md): the
    /// existing limit tests all go through the job-level `with_limits`
    /// (`decode_job.rs`) or the native `DecoderConfig::frame_size_limit`, so
    /// this adapter-level lowering — the one a zencodec caller reaches through
    /// `DecoderConfig::with_limits` — was never exercised. A silent no-op here
    /// is a decode fail-open on untrusted input (the imazen/zenavif#22 class).
    mod config_limits {
        use super::super::AvifDecoderConfig;
        use alloc::borrow::Cow;
        use zencodec::ResourceLimits;
        use zencodec::decode::{Decode as _, DecodeJob as _, DecoderConfig as _};

        extern crate alloc;

        /// 5x3 monochrome AVIF (15 px) — the smallest committed fixture, so a
        /// cap of 1 px is over-limit without allocating anything large.
        const MONO_5X3: &[u8] = include_bytes!("../../tests/vectors/zenavif/mono_5x3_8b_full.avif");

        fn decodes_under(limits: ResourceLimits) -> bool {
            AvifDecoderConfig::new()
                .with_limits(limits)
                .job()
                .decoder(Cow::Borrowed(MONO_5X3), &[])
                .and_then(|d| d.decode())
                .is_ok()
        }

        #[test]
        fn config_level_limits_bound_an_untrusted_decode() {
            // Baseline: no caps -> decodes.
            assert!(
                decodes_under(ResourceLimits::none()),
                "the 5x3 fixture must decode with no limits set"
            );
            // max_pixels below the fixture -> refused.
            assert!(
                !decodes_under(ResourceLimits::none().with_max_pixels(1)),
                "max_pixels = 1 must refuse a 15 px image (config-level cap ignored)"
            );
            // max_width x max_height below the fixture -> refused. Both must
            // be present for the pair to lower (the `&&` in with_limits).
            assert!(
                !decodes_under(ResourceLimits::none().with_max_width(1).with_max_height(1)),
                "max_width x max_height = 1x1 must refuse a 5x3 image"
            );
            // A generous cap must NOT refuse — otherwise the assertions above
            // could pass with a config that rejects everything.
            assert!(
                decodes_under(ResourceLimits::none().with_max_pixels(1_000_000)),
                "a 1 MP cap must still allow the 5x3 fixture"
            );
        }
    }

    mod decode_resource_estimate {
        use super::super::AvifDecoderConfig;
        use zencodec::decode::DecoderConfig as _;
        use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};
        use zenpixels::PixelFormat;

        #[test]
        fn max_bound_tracks_workers_canvases_and_alpha() {
            let rgb = ImageCharacteristics::new(1024, 768, PixelFormat::RGB8_SRGB);
            let rgba = ImageCharacteristics::new(1024, 768, PixelFormat::RGBA8_SRGB);
            let c1 = ComputeEnvironment::conservative().with_cores(1);
            let c40 = ComputeEnvironment::conservative().with_cores(40);
            let c512 = ComputeEnvironment::conservative().with_cores(512);

            let auto = AvifDecoderConfig::new();
            let seq = AvifDecoderConfig::new().with_threads(1);
            let capped = AvifDecoderConfig::new().with_threads(500);

            let e_rgb_1 = auto.estimate_decode_resources(&rgb, &c1);
            let e_rgb_40 = auto.estimate_decode_resources(&rgb, &c40);
            let e_rgb_seq_40 = seq.estimate_decode_resources(&rgb, &c40);
            let e_rgb_cap = capped.estimate_decode_resources(&rgb, &c1);
            let e_rgb_512 = auto.estimate_decode_resources(&rgb, &c512);
            let e_rgba_1 = auto.estimate_decode_resources(&rgba, &c1);

            let est_rgb = e_rgb_1.peak_memory_bytes_est().unwrap();
            let max_rgb_1 = e_rgb_1.peak_memory_bytes_max().unwrap();
            let max_rgb_40 = e_rgb_40.peak_memory_bytes_max().unwrap();
            let max_rgb_seq_40 = e_rgb_seq_40.peak_memory_bytes_max().unwrap();
            let max_rgb_cap = e_rgb_cap.peak_memory_bytes_max().unwrap();
            let max_rgb_512 = e_rgb_512.peak_memory_bytes_max().unwrap();

            // Exact formula for opaque RGB8 with 1 worker: est + 512 KiB + 2 * frame_bytes.
            assert_eq!(
                max_rgb_1,
                est_rgb + 512 * 1024 + rgb.uncompressed_frame_bytes() * 2
            );
            // Explicit with_threads(1) ignores extra compute cores.
            assert_eq!(max_rgb_seq_40, max_rgb_1);
            // Auto mode scales by 512 KiB per worker up to the 256-worker cap.
            if !cfg!(target_family = "wasm") {
                assert_eq!(max_rgb_40 - max_rgb_1, 39 * 512 * 1024);
                assert_eq!(max_rgb_cap - max_rgb_1, 255 * 512 * 1024);
                assert_eq!(max_rgb_512, max_rgb_cap);
            }

            // Alpha adds 24 B/px on top of the wider RGBA frame copies.
            let est_rgba = e_rgba_1.peak_memory_bytes_est().unwrap();
            let max_rgba_1 = e_rgba_1.peak_memory_bytes_max().unwrap();
            assert_eq!(
                max_rgba_1,
                est_rgba + 512 * 1024 + rgba.uncompressed_frame_bytes() * 2 + rgba.pixels() * 24
            );
        }
    }
}
