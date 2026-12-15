//! AVIF decoder implementation wrapping rav1d

#![allow(unsafe_code)]

use crate::config::DecoderConfig;
use crate::convert::{
    add_alpha8, add_alpha16, downscale_to_8bit, scale_pixels_to_u16, state_widened_depth,
};
use crate::decoder_managed::cicp_map::{color_fields_from_container, resolved_matrix_from_nclx};
use crate::decoder_managed::frame_convert::{ContainerProps, FrameConvertOpts, FrameSupplements};
use crate::decoder_managed::metadata::MetadataSource;
use crate::error::{Error, Result};
use crate::image::{
    ChromaSampling, ColorPrimaries, ColorRange, ImageInfo, MatrixCoefficients,
    TransferCharacteristics,
};
use crate::pixel::PixelBufExt as _;
use crate::yuv_convert::{YuvMatrix, YuvRange};
use enough::Stop;
use rgb::{Rgb, Rgba};
use whereat::at;
use zenpixels::PixelBuf;

// This module exists only with the `unsafe-asm` feature, which uses the `rav1d` crate.
#[cfg(feature = "unsafe-asm")]
use rav1d::include::dav1d::data::Dav1dData;
#[cfg(feature = "unsafe-asm")]
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
#[cfg(feature = "unsafe-asm")]
use rav1d::include::dav1d::headers::{
    DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
    DAV1D_PIXEL_LAYOUT_I444, Dav1dPixelLayout, Rav1dSequenceHeader,
};
#[cfg(feature = "unsafe-asm")]
use rav1d::include::dav1d::picture::Dav1dPicture;
#[cfg(feature = "unsafe-asm")]
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_get_picture,
    dav1d_open, dav1d_picture_unref, dav1d_send_data,
};

use std::ffi::c_int;
use std::ptr::NonNull;

/// Own the input reference even when sending fails or leaves data pending.
struct DecoderPacket(Dav1dData);

impl Drop for DecoderPacket {
    fn drop(&mut self) {
        // SAFETY: the data was initialized by dav1d_data_create; unref also
        // accepts the empty value left after dav1d_send_data consumes it.
        unsafe { dav1d_data_unref(NonNull::new(&mut self.0)) };
    }
}

/// Internal rav1d context wrapper with automatic cleanup
struct Rav1dDecoder {
    ctx: Option<Dav1dContext>,
}

impl Rav1dDecoder {
    /// Create a new rav1d decoder with the given configuration
    fn new(config: &DecoderConfig) -> Result<Self> {
        let mut settings = std::mem::MaybeUninit::<Dav1dSettings>::uninit();

        // SAFETY: dav1d_default_settings initializes the settings struct
        unsafe {
            dav1d_default_settings(NonNull::new(settings.as_mut_ptr()).unwrap());
        }

        let mut settings = unsafe { settings.assume_init() };
        settings.n_threads = config.threads as c_int;
        settings.apply_grain = config.apply_grain as c_int;
        settings.frame_size_limit = config.frame_size_limit;

        let mut ctx: Option<Dav1dContext> = None;

        // SAFETY: dav1d_open creates a new decoder context
        let result = unsafe {
            dav1d_open(
                NonNull::new(&mut ctx),
                NonNull::new(&mut settings).map(|p| p.cast()),
            )
        };

        if result.0 < 0 {
            return Err(at!(Error::Decode {
                code: result.0,
                msg: "failed to open decoder",
            }));
        }

        Ok(Self { ctx })
    }

    /// Decode AV1 data and return the picture
    fn decode(&mut self, data: &[u8]) -> Result<DecodedPicture> {
        // EAGAIN is 11 on Linux, 35 on macOS - rav1d uses -EAGAIN for "try again"
        #[cfg(target_os = "linux")]
        const EAGAIN: c_int = -11;
        #[cfg(target_os = "macos")]
        const EAGAIN: c_int = -35;
        #[cfg(target_os = "windows")]
        const EAGAIN: c_int = -11; // Windows doesn't use EAGAIN but use same value

        let ctx = self.ctx.ok_or_else(|| {
            at!(Error::Decode {
                code: -1,
                msg: "decoder context is null",
            })
        })?;

        // rav1d may retain the packet after returning a picture. Give it an
        // owned reference instead of wrapping the caller's borrowed slice with
        // a no-op free callback. Release our reference on every return path.
        let mut packet = DecoderPacket(Dav1dData::default());
        // SAFETY: packet.0 is valid writable storage for the initialized data.
        let dst = unsafe { dav1d_data_create(NonNull::new(&mut packet.0), data.len()) };
        if dst.is_null() {
            return Err(at!(Error::OutOfMemory));
        }
        // SAFETY: dav1d_data_create allocated data.len() bytes, disjoint from
        // the caller's slice. rav1d owns their lifetime through its references.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) };
        let dav1d_data = &mut packet.0;

        // Send data to decoder in a loop until all data is consumed
        // SAFETY: ctx is valid and dav1d_data has been initialized
        loop {
            let result = unsafe { dav1d_send_data(Some(ctx), NonNull::new(&mut *dav1d_data)) };

            if result.0 == 0 {
                // All data consumed
                break;
            } else if result.0 == EAGAIN {
                // Output queue is full, need to drain pictures first
                // For single-frame AVIF this shouldn't happen, but handle it
                let mut picture = Dav1dPicture::default();
                let pic_result =
                    unsafe { dav1d_get_picture(Some(ctx), NonNull::new(&mut picture)) };
                if pic_result.0 == 0 {
                    // Got a picture while draining
                    return Ok(DecodedPicture { picture });
                }
                return Err(at!(Error::Decode {
                    code: pic_result.0,
                    msg: "decoder could not drain pending input",
                }));
            } else if result.0 < 0 {
                return Err(at!(Error::Decode {
                    code: result.0,
                    msg: "failed to send data to decoder",
                }));
            }

            // If data.sz == 0, we're done
            if dav1d_data.sz == 0 {
                break;
            }
        }

        // The first get_picture call enables draining; a second call waits
        // for delayed frame-thread output (rav1d 1.1.0 rav1d_get_picture).
        // EAGAIN after that means more input is required, not asynchronous
        // work to busy-poll. This API has already supplied the whole packet.
        let mut picture = Dav1dPicture::default();
        for attempt in 0..2 {
            // SAFETY: ctx is live and picture is valid writable storage.
            let result = unsafe { dav1d_get_picture(Some(ctx), NonNull::new(&mut picture)) };
            if result.0 == 0 {
                return Ok(DecodedPicture { picture });
            }
            if result.0 != EAGAIN || attempt == 1 {
                return Err(at!(Error::Decode {
                    code: result.0,
                    msg: "AV1 packet did not produce a picture",
                }));
            }
        }
        unreachable!("the second drain attempt always returns")
    }
}

impl Drop for Rav1dDecoder {
    fn drop(&mut self) {
        if self.ctx.is_some() {
            // SAFETY: ctx is valid
            unsafe {
                dav1d_close(NonNull::new(&mut self.ctx));
            }
        }
    }
}

/// Wrapper around Dav1dPicture that handles cleanup
struct DecodedPicture {
    picture: Dav1dPicture,
}

/// Safe `pub(crate)` wrapper around an FFI-decoded AV1 frame.
pub(crate) struct FfiDecodedFrame {
    picture: DecodedPicture,
}

/// Safe `pub(crate)` FFI frame decoder handle.
pub(crate) struct FfiFrameDecoder {
    config: DecoderConfig,
}

impl FfiFrameDecoder {
    pub(crate) fn new(config: &DecoderConfig) -> Self {
        Self {
            config: config.clone(),
        }
    }

    pub(crate) fn decode_frame(&mut self, data: &[u8]) -> Result<FfiDecodedFrame> {
        let mut dec = Rav1dDecoder::new(&self.config)?;
        let picture = dec.decode(data)?;
        Ok(FfiDecodedFrame { picture })
    }
}

impl DecodedPicture {
    /// Get image dimensions
    fn dimensions(&self) -> (u32, u32) {
        (self.picture.p.w as u32, self.picture.p.h as u32)
    }

    /// Get bit depth
    fn bit_depth(&self) -> u8 {
        self.picture.p.bpc as u8
    }

    /// Get pixel layout
    fn layout(&self) -> Dav1dPixelLayout {
        self.picture.p.layout
    }

    /// Get sequence header reference
    fn seq_hdr(&self) -> Option<&Rav1dSequenceHeader> {
        // SAFETY: seq_hdr_ref contains a reference to the sequence header
        // that is valid while picture is alive
        self.picture.seq_hdr_ref.as_ref().map(|arc| {
            // SAFETY: RawArc is valid while picture owns it
            // DRav1d derefs to the Rav1d type
            unsafe { &**arc.as_ref() }
        })
    }

    /// Extract Y plane data as a contiguous Vec with stride = width (copies the data)
    fn y_plane_u8(&self) -> Option<(Vec<u8>, usize, usize, usize)> {
        let (w, h) = self.dimensions();
        let stride = self.picture.stride[0] as usize;
        let data_ptr = self.picture.data[0]?;

        let mut pixels = Vec::with_capacity(w as usize * h as usize);
        for row in 0..h as usize {
            // SAFETY: data pointer is valid for stride * height bytes
            let row_start = unsafe { data_ptr.as_ptr().cast::<u8>().add(row * stride) };
            let row_slice = unsafe { std::slice::from_raw_parts(row_start, w as usize) };
            pixels.extend_from_slice(row_slice);
        }

        Some((pixels, w as usize, h as usize, stride))
    }

    /// Extract Y plane data as 16-bit contiguous Vec (copies the data)
    fn y_plane_u16(&self) -> Option<(Vec<u16>, usize, usize, usize)> {
        let (w, h) = self.dimensions();
        let stride = self.picture.stride[0] as usize;
        let data_ptr = self.picture.data[0]?;

        let mut pixels = Vec::with_capacity(w as usize * h as usize);
        for row in 0..h as usize {
            // SAFETY: data pointer is valid for stride * height bytes
            let row_start = unsafe { data_ptr.as_ptr().cast::<u8>().add(row * stride) };
            let row_slice =
                unsafe { std::slice::from_raw_parts(row_start.cast::<u16>(), w as usize) };
            pixels.extend_from_slice(row_slice);
        }

        Some((pixels, w as usize, h as usize, stride / 2))
    }

    /// Extract all YUV planes as 8-bit with stride = width (copies the data)
    fn yuv_planes_u8(&self) -> Option<YuvPlanes8> {
        let (w, h) = self.dimensions();
        let layout = self.layout();

        let y_stride = self.picture.stride[0] as usize;
        let uv_stride = self.picture.stride[1] as usize;

        let y_ptr = self.picture.data[0]?;
        let u_ptr = self.picture.data[1];
        let v_ptr = self.picture.data[2];

        // Calculate chroma dimensions based on layout
        let (chroma_w, chroma_h) = match layout {
            DAV1D_PIXEL_LAYOUT_I444 => (w as usize, h as usize),
            DAV1D_PIXEL_LAYOUT_I422 => ((w as usize).div_ceil(2), h as usize),
            DAV1D_PIXEL_LAYOUT_I420 => ((w as usize).div_ceil(2), (h as usize).div_ceil(2)),
            DAV1D_PIXEL_LAYOUT_I400 => (0, 0), // Monochrome
            _ => return None,
        };

        // Copy Y plane
        let mut y_data = Vec::with_capacity(w as usize * h as usize);
        for row in 0..h as usize {
            let row_start = unsafe { y_ptr.as_ptr().cast::<u8>().add(row * y_stride) };
            let row_slice = unsafe { std::slice::from_raw_parts(row_start, w as usize) };
            y_data.extend_from_slice(row_slice);
        }

        // Copy U and V planes if present
        let (u_data, v_data) = if layout != DAV1D_PIXEL_LAYOUT_I400 {
            let u_ptr = u_ptr?;
            let v_ptr = v_ptr?;

            let mut u_data = Vec::with_capacity(chroma_w * chroma_h);
            let mut v_data = Vec::with_capacity(chroma_w * chroma_h);

            for row in 0..chroma_h {
                let u_row_start = unsafe { u_ptr.as_ptr().cast::<u8>().add(row * uv_stride) };
                let v_row_start = unsafe { v_ptr.as_ptr().cast::<u8>().add(row * uv_stride) };

                let u_row = unsafe { std::slice::from_raw_parts(u_row_start, chroma_w) };
                let v_row = unsafe { std::slice::from_raw_parts(v_row_start, chroma_w) };

                u_data.extend_from_slice(u_row);
                v_data.extend_from_slice(v_row);
            }

            (u_data, v_data)
        } else {
            (Vec::new(), Vec::new())
        };

        Some(YuvPlanes8 {
            y: y_data,
            u: u_data,
            v: v_data,
            width: w as usize,
            height: h as usize,
            chroma_width: chroma_w,
            chroma_height: chroma_h,
            layout,
        })
    }

    /// Extract all YUV planes as 16-bit with stride = width (copies the data)
    fn yuv_planes_u16(&self) -> Option<YuvPlanes16> {
        let (w, h) = self.dimensions();
        let layout = self.layout();

        let y_stride = self.picture.stride[0] as usize / 2; // In u16 units
        let uv_stride = self.picture.stride[1] as usize / 2;

        let y_ptr = self.picture.data[0]?;
        let u_ptr = self.picture.data[1];
        let v_ptr = self.picture.data[2];

        // Calculate chroma dimensions based on layout
        let (chroma_w, chroma_h) = match layout {
            DAV1D_PIXEL_LAYOUT_I444 => (w as usize, h as usize),
            DAV1D_PIXEL_LAYOUT_I422 => ((w as usize).div_ceil(2), h as usize),
            DAV1D_PIXEL_LAYOUT_I420 => ((w as usize).div_ceil(2), (h as usize).div_ceil(2)),
            DAV1D_PIXEL_LAYOUT_I400 => (0, 0),
            _ => return None,
        };

        // Copy Y plane
        let mut y_data = Vec::with_capacity(w as usize * h as usize);
        for row in 0..h as usize {
            let row_start = unsafe { y_ptr.as_ptr().cast::<u16>().add(row * y_stride) };
            let row_slice = unsafe { std::slice::from_raw_parts(row_start, w as usize) };
            y_data.extend_from_slice(row_slice);
        }

        // Copy U and V planes if present
        let (u_data, v_data) = if layout != DAV1D_PIXEL_LAYOUT_I400 {
            let u_ptr = u_ptr?;
            let v_ptr = v_ptr?;

            let mut u_data = Vec::with_capacity(chroma_w * chroma_h);
            let mut v_data = Vec::with_capacity(chroma_w * chroma_h);

            for row in 0..chroma_h {
                let u_row_start = unsafe { u_ptr.as_ptr().cast::<u16>().add(row * uv_stride) };
                let v_row_start = unsafe { v_ptr.as_ptr().cast::<u16>().add(row * uv_stride) };

                let u_row = unsafe { std::slice::from_raw_parts(u_row_start, chroma_w) };
                let v_row = unsafe { std::slice::from_raw_parts(v_row_start, chroma_w) };

                u_data.extend_from_slice(u_row);
                v_data.extend_from_slice(v_row);
            }

            (u_data, v_data)
        } else {
            (Vec::new(), Vec::new())
        };

        Some(YuvPlanes16 {
            y: y_data,
            u: u_data,
            v: v_data,
            width: w as usize,
            height: h as usize,
            chroma_width: chroma_w,
            chroma_height: chroma_h,
            layout,
        })
    }
}

impl Drop for DecodedPicture {
    fn drop(&mut self) {
        // SAFETY: picture was initialized by dav1d_get_picture
        unsafe {
            dav1d_picture_unref(NonNull::new(&mut self.picture));
        }
    }
}

/// 8-bit YUV plane data (contiguous, stride = width)
struct YuvPlanes8 {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    width: usize,
    height: usize,
    chroma_width: usize,
    #[allow(dead_code)]
    chroma_height: usize,
    layout: Dav1dPixelLayout,
}

impl YuvPlanes8 {
    fn chroma_sampling(&self) -> ChromaSampling {
        match self.layout {
            DAV1D_PIXEL_LAYOUT_I444 => ChromaSampling::Cs444,
            DAV1D_PIXEL_LAYOUT_I422 => ChromaSampling::Cs422,
            DAV1D_PIXEL_LAYOUT_I420 => ChromaSampling::Cs420,
            DAV1D_PIXEL_LAYOUT_I400 => ChromaSampling::Monochrome,
            _ => ChromaSampling::Cs420,
        }
    }
}

/// 16-bit YUV plane data (contiguous, stride = width)
struct YuvPlanes16 {
    y: Vec<u16>,
    u: Vec<u16>,
    v: Vec<u16>,
    width: usize,
    height: usize,
    chroma_width: usize,
    #[allow(dead_code)]
    chroma_height: usize,
    layout: Dav1dPixelLayout,
}

impl YuvPlanes16 {
    fn chroma_sampling(&self) -> ChromaSampling {
        match self.layout {
            DAV1D_PIXEL_LAYOUT_I444 => ChromaSampling::Cs444,
            DAV1D_PIXEL_LAYOUT_I422 => ChromaSampling::Cs422,
            DAV1D_PIXEL_LAYOUT_I420 => ChromaSampling::Cs420,
            DAV1D_PIXEL_LAYOUT_I400 => ChromaSampling::Monochrome,
            _ => ChromaSampling::Cs420,
        }
    }
}

/// Convert rav1d color range to the conversion kernels' range.
fn to_yuv_range(color_range: u8) -> YuvRange {
    if color_range != 0 {
        YuvRange::Full
    } else {
        YuvRange::Limited
    }
}

/// Convert rav1d color range to zenavif ColorRange
fn to_color_range(color_range: u8) -> ColorRange {
    if color_range != 0 {
        ColorRange::Full
    } else {
        ColorRange::Limited
    }
}

/// Decode a raw AV1 OBU temporal unit to tight `u16` YUV planes via the
/// rav1d FFI decoder (upstream rav1d with its full hand-written asm when the
/// `unsafe-asm` feature selects the `rav1d` crate).
///
/// This is the `Av1Backend::Rav1dFfi` arm of the raw-OBU decode seam in
/// `decode_av1.rs` — single-threaded (threads=1) to match the seam's other
/// backends, output shape identical to theirs.
pub(crate) fn decode_obu_yuv_ffi(data: &[u8]) -> Result<crate::decode_av1::DecodedYuv> {
    use crate::decode_av1::DecodedYuv;

    if data.is_empty() {
        return Err(at!(Error::Decode {
            code: -1,
            msg: "empty AV1 OBU data",
        }));
    }
    let config = DecoderConfig::default().threads(1);
    let mut decoder = Rav1dDecoder::new(&config)?;
    let picture = decoder.decode(data)?;

    let (w, h) = picture.dimensions();
    let bit_depth = picture.bit_depth() as i32;
    let layout = picture.layout();
    let monochrome = layout == DAV1D_PIXEL_LAYOUT_I400;
    let (subsampling_x, subsampling_y) = match layout {
        DAV1D_PIXEL_LAYOUT_I422 => (1, 0),
        DAV1D_PIXEL_LAYOUT_I444 => (0, 0),
        // I420 and I400 both signal 1,1 in the sequence header.
        _ => (1, 1),
    };

    let (y, u, v, width_uv, height_uv) = if bit_depth > 8 {
        let p = picture.yuv_planes_u16().ok_or_else(|| {
            at!(Error::Decode {
                code: -1,
                msg: "rav1d FFI picture had no plane data",
            })
        })?;
        (p.y, p.u, p.v, p.chroma_width, p.chroma_height)
    } else {
        let p = picture.yuv_planes_u8().ok_or_else(|| {
            at!(Error::Decode {
                code: -1,
                msg: "rav1d FFI picture had no plane data",
            })
        })?;
        (
            p.y.iter().map(|&s| s as u16).collect(),
            p.u.iter().map(|&s| s as u16).collect(),
            p.v.iter().map(|&s| s as u16).collect(),
            p.chroma_width,
            p.chroma_height,
        )
    };

    Ok(DecodedYuv {
        y,
        u,
        v,
        width: w as usize,
        height: h as usize,
        width_uv,
        height_uv,
        bit_depth,
        monochrome,
        subsampling_x,
        subsampling_y,
    })
}

/// AVIF decoder
pub struct AvifDecoder {
    parser: zenavif_parse::AvifParser<'static>,
    config: DecoderConfig,
    info: ImageInfo,
}

impl AvifDecoder {
    /// Create a new AVIF decoder from raw data
    ///
    /// This parses the AVIF container but does not decode the AV1 data yet.
    pub fn new(data: &[u8], config: &DecoderConfig) -> Result<Self> {
        // Zero-copy AvifParser — primary/alpha data returned as Cow::Borrowed.
        //
        // STRICT container validation, deliberately. `DecodeConfig::default()`
        // is strict; this call site must not re-enable `lenient(true)`.
        //
        // History, so it is not re-broken: this line used to read
        // `DecodeConfig::default().lenient(true)`, justified by the comment
        // "Use lenient parsing to handle files with non-critical validation
        // issues". Commit 0a6606a replaced that comment with a note about
        // zero-copy parsing but kept the `.lenient(true)`, so the reason was
        // gone while the behaviour stayed. What it silently bought was four
        // downgraded container conformance checks — non-zero reserved flags,
        // and three `essential`-flag rules, the worst of which lets an item
        // carrying an *unknown property marked essential* decode with nothing
        // but a log line, even though such an item is by definition unusable.
        //
        // Measured before removing it: of the 227 AVIF files in this repo's
        // corpus, exactly two needed anything from leniency, and both are now
        // handled precisely inside zenavif-parse (`read_pixi` for the extended
        // `pixi` form, and the mislabelled-essential warning for a supported
        // property). See `tests/parser_leniency_scope.rs`.
        let mut parse_config = zenavif_parse::DecodeConfig::default();
        // Forward resource limits to the parser when configured.
        if let Some(mem) = config.parser_peak_memory_limit {
            parse_config = parse_config.with_peak_memory_limit(mem);
        }
        if let Some(mp) = config.parser_total_megapixels_limit {
            parse_config = parse_config.with_total_megapixels_limit(mp);
        }
        if let Some(frames) = config.parser_max_animation_frames {
            parse_config = parse_config.with_max_animation_frames(frames);
        }
        let parser = zenavif_parse::AvifParser::from_owned_with_config(
            data.to_vec(),
            &parse_config,
            &enough::Unstoppable,
        )
        .map_err(|e| e.map_error(Error::Parse))?;

        // Extract metadata from the parsed AVIF. Like the default rav1d-safe
        // backend (decoder_managed), tolerate a metadata-parse failure here: a
        // corrupt AV1 payload is a decode-stage failure, so deferring lets the
        // error surface from the decode pipeline (carrying its whereat trace)
        // instead of as an eager container-parse rejection at construction.
        // See tests/whereat_trace_preservation.rs.
        let info = match crate::decoder_managed::ManagedAvifDecoder::probe_ffi_info(
            &parser,
            config.apply_clean_aperture,
        ) {
            Ok(info) => {
                // Reject oversized frames up front when a limit is configured.
                if config.frame_size_limit > 0 {
                    let total_pixels = info.width.saturating_mul(info.height);
                    if total_pixels > config.frame_size_limit {
                        return Err(at!(Error::ImageTooLarge {
                            width: info.width,
                            height: info.height,
                        }));
                    }
                }
                info
            }
            // Corrupt/unreadable metadata: defer to decode(), which produces the
            // real decode-stage error (with its trace) when the payload is fed
            // to the AV1 decoder.
            Err(_) => ImageInfo::default(),
        };

        Ok(Self {
            parser,
            config: config.clone(),
            info,
        })
    }

    /// Get image metadata
    pub fn info(&self) -> &ImageInfo {
        &self.info
    }

    /// Decode the AVIF image
    pub fn decode(&mut self, stop: &(impl Stop + ?Sized)) -> Result<PixelBuf> {
        // Check for cancellation before starting decode
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        if let Some(grid) = self.parser.grid_config() {
            // A grid descriptor is container syntax, never an AV1 packet.
            // Match the current managed path's explicit transparency limit.
            if self.parser.alpha_data().is_some() || self.parser.has_alpha_aux_items() {
                return Err(at!(Error::Unsupported(
                    "grid AVIF with alpha auxiliary items: alpha-grid stitching is not implemented"
                )));
            }
            let (width, height) = (grid.output_width, grid.output_height);
            if self.config.frame_size_limit > 0
                && u64::from(width) * u64::from(height) > u64::from(self.config.frame_size_limit)
            {
                return Err(at!(Error::ImageTooLarge { width, height }));
            }
            let rows = usize::from(grid.rows);
            let cols = usize::from(grid.columns);
            let count = crate::decoder_managed::grid::check_grid_tile_count(
                rows,
                cols,
                self.parser.grid_tile_count(),
            )?;
            let mut stitcher = crate::decoder_managed::grid::GridOverlayStitcher::new(
                rows,
                cols,
                width as usize,
                height as usize,
                self.config.alloc_pref,
                self.config.max_memory_bytes,
                0,
            );
            let mut first_tile_info: Option<ImageInfo> = None;
            for i in 0..count {
                stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                let data = self
                    .parser
                    .tile_data(i)
                    .map_err(|e| e.map_error(Error::Parse))?;
                let sel = crate::layer_select::LayerSelection::from_parser_tile(&self.parser, i)?;
                let (tile_px, tile_info) =
                    self.decode_coded_item(&data, sel, FrameSupplements::default(), false, stop)?;
                if first_tile_info.is_none() {
                    first_tile_info = Some(tile_info);
                }
                stitcher.push_tile(tile_px, ChromaSampling::Cs420)?;
            }
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
            let (mut stitched, _) = stitcher.finish()?;
            let (out_w, out_h) = if let Some(ref mut info) = first_tile_info {
                if !self.parser.pre_transforms().is_empty() {
                    stitched = crate::overlay::apply_pre_transforms(
                        stitched,
                        self.parser.pre_transforms(),
                        Some(info.chroma_sampling),
                        self.config.apply_clean_aperture,
                        self.config.alloc_pref,
                        stop,
                    )?;
                }
                let (cw, ch, clap_crop) = crate::clap::CleanApertureCrop::resolve_dims(
                    stitched.width(),
                    stitched.height(),
                    self.parser.clean_aperture().copied(),
                    info.chroma_sampling,
                    self.config.apply_clean_aperture,
                )?;
                if let Some(crop) = clap_crop {
                    stitched = crop.apply(stitched, self.config.alloc_pref, stop)?;
                }
                info.width = cw;
                info.height = ch;
                info.has_alpha = false;
                info.exif = std::mem::take(&mut self.info.exif);
                info.xmp = std::mem::take(&mut self.info.xmp);
                info.gain_map = std::mem::take(&mut self.info.gain_map);
                info.depth_map = std::mem::take(&mut self.info.depth_map);
                self.info = info.clone();
                (cw, ch)
            } else {
                (width, height)
            };
            let _ = (out_w, out_h);
            return Ok(stitched);
        }
        let primary_data = self
            .parser
            .primary_data()
            .map_err(|e| e.map_error(Error::Parse))?;
        let sup = FrameSupplements {
            exif: self.info.exif.clone(),
            xmp: self.info.xmp.clone(),
            gain_map: self.info.gain_map.clone(),
            depth_map: self.info.depth_map.clone(),
        };
        let has_pre = !self.parser.pre_transforms().is_empty();
        let sel = crate::layer_select::LayerSelection::from_parser_primary(&self.parser)?;
        let (mut pixels, mut info) = self.decode_coded_item(
            &primary_data,
            sel,
            sup,
            self.config.apply_clean_aperture && !has_pre,
            stop,
        )?;
        if has_pre {
            pixels = crate::overlay::apply_pre_transforms(
                pixels,
                self.parser.pre_transforms(),
                Some(info.chroma_sampling),
                self.config.apply_clean_aperture,
                self.config.alloc_pref,
                stop,
            )?;
            if self.config.apply_clean_aperture
                && let Some(clap) = self.parser.clean_aperture().copied()
            {
                let crop = crate::clap::CleanApertureCrop::resolve(
                    pixels.width(),
                    pixels.height(),
                    clap,
                    Some(info.chroma_sampling),
                )?;
                pixels = crop.apply(pixels, self.config.alloc_pref, stop)?;
            }
            info.width = pixels.width();
            info.height = pixels.height();
        }
        self.info = info;
        Ok(pixels)
    }

    fn decode_coded_item(
        &self,
        data: &[u8],
        sel: crate::layer_select::LayerSelection,
        sup: FrameSupplements,
        apply_clean_aperture: bool,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, ImageInfo)> {
        let mut backend =
            crate::decoder_managed::frame_backend::Av1FrameBackend::new_ffi(&self.config);
        let primary = backend.decode_frame_with_selection(data, sel, stop)?;
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let alpha = if let Some(alpha_result) = self.parser.alpha_data() {
            let alpha_data = alpha_result.map_err(|e| e.map_error(Error::Parse))?;
            Some(backend.decode_frame(&alpha_data, stop)?)
        } else {
            None
        };

        let props = ContainerProps::from_parser(&self.parser, MetadataSource::Primary);
        let opts = FrameConvertOpts {
            prefer_8bit: self.config.prefer_8bit,
            native_gray: false,
            apply_clean_aperture,
            alloc_pref: self.config.alloc_pref,
        };
        crate::decoder_managed::frame_backend::FfiFrameBackend::convert_to_image(
            primary, alpha, props, sup, opts, stop,
        )
    }
}

fn ffi_chroma_sampling(layout: Dav1dPixelLayout) -> ChromaSampling {
    match layout {
        DAV1D_PIXEL_LAYOUT_I444 => ChromaSampling::Cs444,
        DAV1D_PIXEL_LAYOUT_I422 => ChromaSampling::Cs422,
        DAV1D_PIXEL_LAYOUT_I420 => ChromaSampling::Cs420,
        DAV1D_PIXEL_LAYOUT_I400 => ChromaSampling::Monochrome,
        _ => ChromaSampling::Cs420,
    }
}

/// Convert a decoded FFI rav1d primary (+ optional alpha) frame into a [`PixelBuf`] and [`ImageInfo`].
pub(crate) fn convert_ffi_to_image(
    primary: FfiDecodedFrame,
    alpha: Option<FfiDecodedFrame>,
    props: ContainerProps<'_>,
    sup: FrameSupplements,
    opts: FrameConvertOpts,
    stop: &(impl Stop + ?Sized),
) -> Result<(PixelBuf, ImageInfo)> {
    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
    let color_picture = primary.picture;
    let (width, height) = color_picture.dimensions();
    let bit_depth = color_picture.bit_depth();
    let seq_hdr = color_picture.seq_hdr();
    let yuv_range = seq_hdr
        .map(|h| to_yuv_range(h.color_range))
        .unwrap_or(YuvRange::Limited);
    let color_range = seq_hdr
        .map(|h| to_color_range(h.color_range))
        .unwrap_or(ColorRange::Limited);
    let matrix_coefficients = MatrixCoefficients(seq_hdr.map(|h| h.mtrx.0).unwrap_or(2));
    let (color_primaries, transfer_characteristics, icc_profile) = color_fields_from_container(
        props.nclx,
        props.color,
        ColorPrimaries(seq_hdr.map(|h| h.pri.0).unwrap_or(2)),
        TransferCharacteristics(seq_hdr.map(|h| h.trc.0).unwrap_or(2)),
    );
    let chroma_sampling = ffi_chroma_sampling(color_picture.layout());
    let has_alpha = alpha.is_some();

    let mut info = ImageInfo {
        width,
        height,
        bit_depth,
        has_alpha,
        premultiplied_alpha: props.premultiplied_alpha,
        monochrome: chroma_sampling == ChromaSampling::Monochrome,
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
        color_range,
        chroma_sampling,
        icc_profile,
        rotation: props.spatial.rotation,
        mirror: props.spatial.mirror,
        clean_aperture: props.spatial.clean_aperture,
        pixel_aspect_ratio: props.spatial.pixel_aspect_ratio,
        content_light_level: props.content_light_level,
        mastering_display: props.mastering_display,
        exif: sup.exif,
        xmp: sup.xmp,
        gain_map: sup.gain_map,
        depth_map: sup.depth_map,
    };
    let (cropped_w, cropped_h, clap_crop) = crate::clap::CleanApertureCrop::resolve_dims(
        info.width,
        info.height,
        info.clean_aperture,
        info.chroma_sampling,
        opts.apply_clean_aperture,
    )?;

    let resolved = if info.chroma_sampling == ChromaSampling::Monochrome {
        None
    } else {
        Some(resolved_matrix_from_nclx(
            info.matrix_coefficients,
            info.color_primaries,
            props.nclx,
        )?)
    };
    let is_identity = matches!(
        resolved,
        Some(crate::cicp_resolve::ResolvedMatrix::Identity)
    );
    let matrix = resolved
        .and_then(|r| r.to_our())
        .unwrap_or(YuvMatrix::Bt601);

    let mut image = if bit_depth == 8 {
        let planes = color_picture.yuv_planes_u8().ok_or_else(|| {
            at!(Error::Decode {
                code: -1,
                msg: "failed to extract YUV planes",
            })
        })?;

        match planes.chroma_sampling() {
            ChromaSampling::Monochrome => convert_mono8(
                &planes,
                yuv_range,
                has_alpha,
                opts.native_gray,
                opts.alloc_pref,
            )?,
            ChromaSampling::Cs444 if is_identity => {
                convert_identity8(&planes, yuv_range, has_alpha)?
            }
            _ if is_identity => {
                return Err(at!(Error::Unsupported(
                    "matrix_coefficients=0 (identity/GBR) requires 4:4:4 chroma; \
                     subsampled identity has no defined reconstruction"
                )));
            }
            _ => convert_yuv8(&planes, yuv_range, matrix, has_alpha, opts.alloc_pref)?,
        }
    } else {
        let planes = color_picture.yuv_planes_u16().ok_or_else(|| {
            at!(Error::Decode {
                code: -1,
                msg: "failed to extract YUV planes",
            })
        })?;

        match planes.chroma_sampling() {
            ChromaSampling::Monochrome => convert_mono16(
                &planes,
                yuv_range,
                bit_depth,
                has_alpha,
                opts.native_gray,
                opts.alloc_pref,
            )?,
            ChromaSampling::Cs444 if is_identity => {
                convert_identity16(&planes, yuv_range, bit_depth, has_alpha)?
            }
            _ if is_identity => {
                return Err(at!(Error::Unsupported(
                    "matrix_coefficients=0 (identity/GBR) requires 4:4:4 chroma; \
                     subsampled identity has no defined reconstruction"
                )));
            }
            _ => convert_yuv16(
                &planes,
                yuv_range,
                matrix,
                bit_depth,
                has_alpha,
                opts.alloc_pref,
            )?,
        }
    };

    drop(color_picture);
    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

    if bit_depth > 8 && bit_depth < 16 {
        scale_pixels_to_u16(&mut image, bit_depth);
    }

    let mut widened_alpha_bits = Some(bit_depth);

    if let Some(alpha_frame) = alpha {
        let alpha_picture = alpha_frame.picture;
        if alpha_picture.dimensions() != (width, height) {
            return Err(at!(Error::Malformed(
                "alpha item dimensions do not match the primary item"
            )));
        }
        let alpha_color_range = alpha_picture
            .seq_hdr()
            .map(|h| to_color_range(h.color_range))
            .unwrap_or(ColorRange::Limited);

        let alpha_bit_depth = alpha_picture.bit_depth();
        let premultiplied = props.premultiplied_alpha;
        widened_alpha_bits = (!premultiplied).then_some(alpha_bit_depth);

        if alpha_bit_depth == 8 {
            let (y_data, w, h, _) = alpha_picture.y_plane_u8().ok_or_else(|| {
                at!(Error::Decode {
                    code: -1,
                    msg: "failed to extract alpha plane",
                })
            })?;

            add_alpha8(
                &mut image,
                y_data.chunks(w),
                w,
                h,
                alpha_color_range,
                premultiplied,
            )?;
        } else {
            let (y_data, w, h, _) = alpha_picture.y_plane_u16().ok_or_else(|| {
                at!(Error::Decode {
                    code: -1,
                    msg: "failed to extract alpha plane",
                })
            })?;

            add_alpha16(
                &mut image,
                y_data.chunks(w),
                w,
                h,
                alpha_color_range,
                alpha_bit_depth,
                premultiplied,
            )?;
        }
    }

    if let Some(crop) = clap_crop {
        image = crop.apply(image, opts.alloc_pref, stop)?;
        info.width = cropped_w;
        info.height = cropped_h;
    }

    if opts.prefer_8bit && bit_depth > 8 {
        image = downscale_to_8bit(image);
    } else if bit_depth > 8
        && bit_depth < 16
        && let Some(alpha_bits) = widened_alpha_bits
    {
        state_widened_depth(&mut image, bit_depth, alpha_bits);
    }

    let descriptor = crate::convert::descriptor_with_cicp(image.format(), &info);
    Ok((image.retag(descriptor), info))
}

fn convert_mono8(
    planes: &YuvPlanes8,
    yuv_range: YuvRange,
    has_alpha: bool,
    native_gray: bool,
    alloc_pref: crate::alloc_util::AllocPref,
) -> Result<PixelBuf> {
    let (width, height) = (planes.width, planes.height);
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let range = yuv_range;
    if native_gray && !has_alpha {
        let mut out =
            crate::alloc_util::alloc_zeroed::<rgb::Gray<u8>>(alloc_pref, true, pixel_count)?;
        crate::yuv_convert::yuv400_to_rgbx_strip::<u8, rgb::Gray<u8>>(
            &planes.y, width, width, 0, height, range, 8, &mut out,
        );
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    } else if has_alpha {
        let mut out = crate::alloc_util::alloc_zeroed::<Rgba<u8>>(alloc_pref, true, pixel_count)?;
        crate::yuv_convert::yuv400_to_rgbx_strip::<u8, Rgba<u8>>(
            &planes.y, width, width, 0, height, range, 8, &mut out,
        );
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    } else {
        let mut out = crate::alloc_util::alloc_zeroed::<Rgb<u8>>(alloc_pref, true, pixel_count)?;
        crate::yuv_convert::yuv400_to_rgbx_strip::<u8, Rgb<u8>>(
            &planes.y, width, width, 0, height, range, 8, &mut out,
        );
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    }
}

fn convert_mono16(
    planes: &YuvPlanes16,
    yuv_range: YuvRange,
    bit_depth: u8,
    has_alpha: bool,
    native_gray: bool,
    alloc_pref: crate::alloc_util::AllocPref,
) -> Result<PixelBuf> {
    let (width, height) = (planes.width, planes.height);
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let range = yuv_range;
    if native_gray && !has_alpha {
        let mut out =
            crate::alloc_util::alloc_zeroed::<rgb::Gray<u16>>(alloc_pref, true, pixel_count)?;
        crate::yuv_convert::yuv400_to_rgbx_strip::<u16, rgb::Gray<u16>>(
            &planes.y, width, width, 0, height, range, bit_depth, &mut out,
        );
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    } else if has_alpha {
        let mut out = crate::alloc_util::alloc_zeroed::<Rgba<u16>>(alloc_pref, true, pixel_count)?;
        crate::yuv_convert::yuv400_to_rgbx_strip::<u16, Rgba<u16>>(
            &planes.y, width, width, 0, height, range, bit_depth, &mut out,
        );
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    } else {
        let mut out = crate::alloc_util::alloc_zeroed::<Rgb<u16>>(alloc_pref, true, pixel_count)?;
        crate::yuv_convert::yuv400_to_rgbx_strip::<u16, Rgb<u16>>(
            &planes.y, width, width, 0, height, range, bit_depth, &mut out,
        );
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    }
}

fn convert_yuv8(
    planes: &YuvPlanes8,
    yuv_range: YuvRange,
    matrix: YuvMatrix,
    has_alpha: bool,
    alloc_pref: crate::alloc_util::AllocPref,
) -> Result<PixelBuf> {
    let (width, height) = (planes.width, planes.height);
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let range = yuv_range;
    if has_alpha {
        let mut out = crate::alloc_util::alloc_zeroed::<Rgba<u8>>(alloc_pref, true, pixel_count)?;
        match planes.chroma_sampling() {
            ChromaSampling::Cs420 => crate::yuv_convert::yuv420_to_rgba8_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                height,
                0,
                height,
                range,
                matrix,
                &mut out,
            ),
            ChromaSampling::Cs422 => crate::yuv_convert::yuv422_to_rgba8_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                0,
                height,
                range,
                matrix,
                &mut out,
            ),
            ChromaSampling::Cs444 => crate::yuv_convert::yuv444_to_rgba8_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                0,
                height,
                range,
                matrix,
                &mut out,
            ),
            ChromaSampling::Monochrome => {
                return Err(at!(Error::Malformed(
                    "monochrome frame reached planar conversion"
                )));
            }
        }
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    } else {
        let mut out = crate::alloc_util::alloc_zeroed::<Rgb<u8>>(alloc_pref, true, pixel_count)?;
        match planes.chroma_sampling() {
            ChromaSampling::Cs420 => crate::yuv_convert::yuv420_to_rgb8_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                height,
                0,
                height,
                range,
                matrix,
                &mut out,
            ),
            ChromaSampling::Cs422 => crate::yuv_convert::yuv422_to_rgb8_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                0,
                height,
                range,
                matrix,
                &mut out,
            ),
            ChromaSampling::Cs444 => crate::yuv_convert::yuv444_to_rgb8_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                0,
                height,
                range,
                matrix,
                &mut out,
            ),
            ChromaSampling::Monochrome => {
                return Err(at!(Error::Malformed(
                    "monochrome frame reached planar conversion"
                )));
            }
        }
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    }
}

fn convert_identity8(
    planes: &YuvPlanes8,
    yuv_range: YuvRange,
    has_alpha: bool,
) -> Result<PixelBuf> {
    let (width, height) = (planes.width, planes.height);
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let limited = matches!(yuv_range, YuvRange::Limited);
    let map = |v: u8| -> u8 {
        if limited {
            let c = u32::from(v.saturating_sub(16)).min(219);
            ((c * 255 + 109) / 219) as u8
        } else {
            v
        }
    };
    if has_alpha {
        let mut out: Vec<Rgba<u8>> = Vec::with_capacity(pixel_count);
        for i in 0..pixel_count {
            out.push(Rgba {
                r: map(planes.v[i]),
                g: map(planes.y[i]),
                b: map(planes.u[i]),
                a: 255,
            });
        }
        Ok(crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))?)
    } else {
        let mut out: Vec<Rgb<u8>> = Vec::with_capacity(pixel_count);
        for i in 0..pixel_count {
            out.push(Rgb {
                r: map(planes.v[i]),
                g: map(planes.y[i]),
                b: map(planes.u[i]),
            });
        }
        Ok(crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))?)
    }
}

fn convert_identity16(
    planes: &YuvPlanes16,
    yuv_range: YuvRange,
    bit_depth: u8,
    has_alpha: bool,
) -> Result<PixelBuf> {
    let (width, height) = (planes.width, planes.height);
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let limited = matches!(yuv_range, YuvRange::Limited);
    let max = (1u32 << bit_depth) - 1;
    let smin = 16u32 << (bit_depth - 8);
    let span = 219u32 << (bit_depth - 8);
    let map = |v: u16| -> u16 {
        if limited {
            let c = u32::from(v).saturating_sub(smin).min(span);
            ((c * max + span / 2) / span) as u16
        } else {
            v
        }
    };
    if has_alpha {
        let mut out: Vec<Rgba<u16>> = Vec::with_capacity(pixel_count);
        for i in 0..pixel_count {
            out.push(Rgba {
                r: map(planes.v[i]),
                g: map(planes.y[i]),
                b: map(planes.u[i]),
                a: max as u16,
            });
        }
        Ok(crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))?)
    } else {
        let mut out: Vec<Rgb<u16>> = Vec::with_capacity(pixel_count);
        for i in 0..pixel_count {
            out.push(Rgb {
                r: map(planes.v[i]),
                g: map(planes.y[i]),
                b: map(planes.u[i]),
            });
        }
        Ok(crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))?)
    }
}

fn convert_yuv16(
    planes: &YuvPlanes16,
    yuv_range: YuvRange,
    matrix: YuvMatrix,
    bit_depth: u8,
    has_alpha: bool,
    alloc_pref: crate::alloc_util::AllocPref,
) -> Result<PixelBuf> {
    let (width, height) = (planes.width, planes.height);
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let range = yuv_range;
    if has_alpha {
        let mut out = crate::alloc_util::alloc_zeroed::<Rgba<u16>>(alloc_pref, true, pixel_count)?;
        match planes.chroma_sampling() {
            ChromaSampling::Cs420 => crate::yuv_convert::yuv420_to_rgba16_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                height,
                0,
                height,
                range,
                matrix,
                bit_depth,
                &mut out,
            ),
            ChromaSampling::Cs422 => crate::yuv_convert::yuv422_to_rgba16_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                0,
                height,
                range,
                matrix,
                bit_depth,
                &mut out,
            ),
            ChromaSampling::Cs444 => crate::yuv_convert::yuv444_to_rgba16_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                0,
                height,
                range,
                matrix,
                bit_depth,
                &mut out,
            ),
            ChromaSampling::Monochrome => {
                return Err(at!(Error::Malformed(
                    "monochrome frame reached planar conversion"
                )));
            }
        }
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    } else {
        let mut out = crate::alloc_util::alloc_zeroed::<Rgb<u16>>(alloc_pref, true, pixel_count)?;
        match planes.chroma_sampling() {
            ChromaSampling::Cs420 => crate::yuv_convert::yuv420_to_rgb16_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                height,
                0,
                height,
                range,
                matrix,
                bit_depth,
                &mut out,
            ),
            ChromaSampling::Cs422 => crate::yuv_convert::yuv422_to_rgb16_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                0,
                height,
                range,
                matrix,
                bit_depth,
                &mut out,
            ),
            ChromaSampling::Cs444 => crate::yuv_convert::yuv444_to_rgb16_strip(
                &planes.y,
                width,
                &planes.u,
                planes.chroma_width,
                &planes.v,
                planes.chroma_width,
                width,
                0,
                height,
                range,
                matrix,
                bit_depth,
                &mut out,
            ),
            ChromaSampling::Monochrome => {
                return Err(at!(Error::Malformed(
                    "monochrome frame reached planar conversion"
                )));
            }
        }
        crate::pixel::from_pixels(out, width as u32, height as u32)
            .map_err(|_| at!(Error::OutOfMemory))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_without_frame_returns_error() {
        // A valid temporal delimiter OBU has no picture. End-of-input must
        // return an error, not poll EAGAIN forever.
        let mut decoder = Rav1dDecoder::new(&DecoderConfig::new().threads(1)).unwrap();
        assert!(decoder.decode(&[0x12, 0]).is_err());
    }

    fn build_synthetic_2x1_grid_from_mono_5x3() -> Vec<u8> {
        let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
        let parser = zenavif_parse::AvifParser::from_bytes(&base).unwrap();
        let tile = parser.primary_data().unwrap();
        let av1c_payload = [0x81u8, 0x00, 0x10, 0x00]; // 8-bit monochrome
        fn mk_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + payload.len());
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(fourcc);
            out.extend_from_slice(payload);
            out
        }
        fn mk_full(fourcc: &[u8; 4], v: u8, f: [u8; 3], payload: &[u8]) -> Vec<u8> {
            let mut p = Vec::with_capacity(4 + payload.len());
            p.push(v);
            p.extend_from_slice(&f);
            p.extend_from_slice(payload);
            mk_box(fourcc, &p)
        }
        let ftyp = mk_box(b"ftyp", b"avif\0\0\0\0avifmif1");
        let hdlr = mk_full(
            b"hdlr",
            0,
            [0; 3],
            &[
                0, 0, 0, 0, b'p', b'i', b'c', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        );
        let pitm = mk_full(b"pitm", 0, [0; 3], &1u16.to_be_bytes());
        let infe1 = mk_full(b"infe", 2, [0; 3], &[0, 1, 0, 0, b'g', b'r', b'i', b'd', 0]);
        let infe2 = mk_full(b"infe", 2, [0; 3], &[0, 2, 0, 0, b'a', b'v', b'0', b'1', 0]);
        let infe3 = mk_full(b"infe", 2, [0; 3], &[0, 3, 0, 0, b'a', b'v', b'0', b'1', 0]);
        let mut iinf_p = Vec::new();
        iinf_p.extend_from_slice(&3u16.to_be_bytes());
        iinf_p.extend_from_slice(&infe1);
        iinf_p.extend_from_slice(&infe2);
        iinf_p.extend_from_slice(&infe3);
        let iinf = mk_full(b"iinf", 0, [0; 3], &iinf_p);

        let mut dimg_p = Vec::new();
        dimg_p.extend_from_slice(&1u16.to_be_bytes());
        dimg_p.extend_from_slice(&2u16.to_be_bytes());
        dimg_p.extend_from_slice(&2u16.to_be_bytes());
        dimg_p.extend_from_slice(&3u16.to_be_bytes());
        let iref = mk_full(b"iref", 0, [0; 3], &mk_box(b"dimg", &dimg_p));

        let ispe_grid = mk_full(b"ispe", 0, [0; 3], &[0, 0, 0, 10, 0, 0, 0, 3]);
        let ispe_tile = mk_full(b"ispe", 0, [0; 3], &[0, 0, 0, 5, 0, 0, 0, 3]);
        let av1c_box = mk_box(b"av1C", &av1c_payload);
        let irot = mk_box(b"irot", &[1]); // 90 deg CCW
        let clli = mk_box(b"clli", &[0x03, 0xe8, 0x01, 0x90]); // 1000, 400
        let mdcv = mk_box(
            b"mdcv",
            &[
                0x33, 0xc2, 0x86, 0xc4, 0x1d, 0x4c, 0x0b, 0xb8, // G, B
                0x84, 0xd0, 0x3e, 0x80, 0x3d, 0x13, 0x40, 0x42, // R, W
                0x00, 0x98, 0x96, 0x80, 0x00, 0x00, 0x00, 0x01, // max/min lum
            ],
        );
        let mut ipco_p = Vec::new();
        ipco_p.extend_from_slice(&ispe_grid); // 1
        ipco_p.extend_from_slice(&ispe_tile); // 2
        ipco_p.extend_from_slice(&av1c_box); // 3
        ipco_p.extend_from_slice(&irot); // 4
        ipco_p.extend_from_slice(&clli); // 5
        ipco_p.extend_from_slice(&mdcv); // 6
        let ipco = mk_box(b"ipco", &ipco_p);
        let ipma = mk_full(
            b"ipma",
            0,
            [0; 3],
            &[
                0, 0, 0, 3, // 3 items
                0, 1, 4, 0x81, 0x04, 0x05, 0x06, // item 1: ispe_grid + irot + clli + mdcv
                0, 2, 2, 0x82, 0x83, // item 2: ispe_tile + av1C
                0, 3, 2, 0x82, 0x83, // item 3: ispe_tile + av1C
            ],
        );
        let iprp = mk_box(b"iprp", &[ipco, ipma].concat());
        let idat = mk_box(b"idat", &[0, 0, 0, 1, 0, 10, 0, 3]); // 1 row x 2 cols, 10x3

        let build_meta = |mdat_off: u32| -> Vec<u8> {
            let mut iloc_p = Vec::new();
            iloc_p.extend_from_slice(&[0x44, 0x00]); // 4B off, 4B len
            iloc_p.extend_from_slice(&3u16.to_be_bytes()); // 3 items
            // item 1: idat (method = 1)
            iloc_p.extend_from_slice(&1u16.to_be_bytes());
            iloc_p.extend_from_slice(&1u16.to_be_bytes()); // method 1
            iloc_p.extend_from_slice(&0u16.to_be_bytes()); // dref
            iloc_p.extend_from_slice(&1u16.to_be_bytes()); // 1 extent
            iloc_p.extend_from_slice(&0u32.to_be_bytes());
            iloc_p.extend_from_slice(&8u32.to_be_bytes());
            // item 2 & 3: file offset mdat_off
            for id in [2u16, 3u16] {
                iloc_p.extend_from_slice(&id.to_be_bytes());
                iloc_p.extend_from_slice(&0u16.to_be_bytes()); // method 0
                iloc_p.extend_from_slice(&0u16.to_be_bytes()); // dref
                iloc_p.extend_from_slice(&1u16.to_be_bytes()); // 1 extent
                iloc_p.extend_from_slice(&mdat_off.to_be_bytes());
                iloc_p.extend_from_slice(&(tile.len() as u32).to_be_bytes());
            }
            let iloc = mk_full(b"iloc", 1, [0; 3], &iloc_p);
            mk_full(
                b"meta",
                0,
                [0; 3],
                &[
                    hdlr.clone(),
                    pitm.clone(),
                    iloc,
                    iinf.clone(),
                    iref.clone(),
                    iprp.clone(),
                    idat.clone(),
                ]
                .concat(),
            )
        };
        let dummy = build_meta(0);
        let mdat_off = (ftyp.len() + dummy.len() + 8) as u32;
        let meta = build_meta(mdat_off);
        let mdat = mk_box(b"mdat", &tile);
        [ftyp, meta, mdat].concat()
    }

    #[test]
    fn info_populates_container_metadata_and_hdr_fields() {
        // Every fixture here is git-tracked (clean checkout safe).
        let sidecars =
            std::fs::read("zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif").unwrap();
        let managed = crate::ManagedAvifDecoder::new(&sidecars, &DecoderConfig::default()).unwrap();
        let managed_info = managed.probe_info().unwrap();
        let mut ffi_dec = AvifDecoder::new(&sidecars, &DecoderConfig::default()).unwrap();
        assert_eq!(ffi_dec.info().exif, managed_info.exif);
        assert_eq!(ffi_dec.info().xmp, managed_info.xmp);
        assert!(ffi_dec.info().exif.is_some());
        assert!(ffi_dec.info().xmp.is_some());
        ffi_dec.decode(&enough::Unstoppable).unwrap();
        assert_eq!(ffi_dec.info().exif, managed_info.exif);
        assert_eq!(ffi_dec.info().xmp, managed_info.xmp);

        let icc = std::fs::read("tests/vectors/zenavif/mono_gradient_8b_rgbicc.avif").unwrap();
        let managed_icc = crate::ManagedAvifDecoder::new(&icc, &DecoderConfig::default()).unwrap();
        let managed_icc_info = managed_icc.probe_info().unwrap();
        let mut ffi_icc = AvifDecoder::new(&icc, &DecoderConfig::default()).unwrap();
        assert_eq!(ffi_icc.info().icc_profile, managed_icc_info.icc_profile);
        assert!(ffi_icc.info().icc_profile.is_some());
        ffi_icc.decode(&enough::Unstoppable).unwrap();
        assert_eq!(ffi_icc.info().icc_profile, managed_icc_info.icc_profile);

        let orient =
            std::fs::read("tests/vectors/libavif/clap_irot_imir_non_essential.avif").unwrap();
        let managed_o = crate::ManagedAvifDecoder::new(&orient, &DecoderConfig::default()).unwrap();
        let managed_o_info = managed_o.probe_info().unwrap();
        let mut ffi_o = AvifDecoder::new(&orient, &DecoderConfig::default()).unwrap();
        assert_eq!(ffi_o.info().rotation, managed_o_info.rotation);
        assert_eq!(ffi_o.info().mirror, managed_o_info.mirror);
        assert_eq!(ffi_o.info().clean_aperture, managed_o_info.clean_aperture);
        ffi_o.decode(&enough::Unstoppable).unwrap();
        assert_eq!(ffi_o.info().rotation, managed_o_info.rotation);
        assert_eq!(ffi_o.info().mirror, managed_o_info.mirror);
        assert_eq!(ffi_o.info().clean_aperture, managed_o_info.clean_aperture);

        let grid = build_synthetic_2x1_grid_from_mono_5x3();
        let managed_g = crate::ManagedAvifDecoder::new(&grid, &DecoderConfig::default()).unwrap();
        let managed_g_info = managed_g.probe_info().unwrap();
        let mut ffi_g = AvifDecoder::new(&grid, &DecoderConfig::default()).unwrap();
        assert_eq!((ffi_g.info().width, ffi_g.info().height), (10, 3));
        assert_eq!(ffi_g.info().rotation, managed_g_info.rotation);
        assert!(ffi_g.info().content_light_level.is_some());
        assert!(ffi_g.info().mastering_display.is_some());
        assert_eq!(
            ffi_g.info().content_light_level,
            managed_g_info.content_light_level
        );
        assert_eq!(
            ffi_g.info().mastering_display,
            managed_g_info.mastering_display
        );
        assert_eq!(ffi_g.info().chroma_sampling, ChromaSampling::Monochrome);
        let px_g = ffi_g.decode(&enough::Unstoppable).unwrap();
        assert_eq!((px_g.width(), px_g.height()), (10, 3));
        assert_eq!((ffi_g.info().width, ffi_g.info().height), (10, 3));
        assert_eq!(ffi_g.info().rotation, managed_g_info.rotation);
        assert_eq!(
            ffi_g.info().content_light_level,
            managed_g_info.content_light_level
        );
        assert_eq!(
            ffi_g.info().mastering_display,
            managed_g_info.mastering_display
        );
    }

    #[test]
    fn ffi_decoder_filters_a1op_and_lsel_with_managed_parity() {
        // Every vector here is git-tracked (clean checkout safe).
        let v0 = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
        let v1 = std::fs::read("tests/vectors/libavif/kodim23_yuv420_8bpc.avif").unwrap();
        let p0 = zenavif_parse::AvifParser::from_bytes(&v0).unwrap();
        let p1 = zenavif_parse::AvifParser::from_bytes(&v1).unwrap();
        let obu0 = p0.primary_data().unwrap();
        let obu1 = p1.primary_data().unwrap();

        fn tag_obus_spatial(data: &[u8], spatial_id: u8, force_inter: bool) -> Vec<u8> {
            let mut out = Vec::new();
            let mut pos = 0usize;
            while pos < data.len() {
                let b0 = data[pos];
                let has_ext = (b0 & 0x04) != 0;
                let has_size = (b0 & 0x02) != 0;
                let obu_type = (b0 >> 3) & 0x0F;
                let mut cur = pos + 1;
                if has_ext {
                    cur += 1;
                }
                let end = if has_size {
                    let mut sz = 0usize;
                    let mut shift = 0u32;
                    loop {
                        let byte = data[cur];
                        cur += 1;
                        sz |= usize::from(byte & 0x7F) << shift;
                        if (byte & 0x80) == 0 {
                            break;
                        }
                        shift += 7;
                    }
                    cur + sz
                } else {
                    data.len()
                };
                if matches!(obu_type, 1 | 2) {
                    if spatial_id == 0 {
                        out.extend_from_slice(&data[pos..end]);
                    }
                } else {
                    let new_b0 = b0 | 0x04;
                    out.push(new_b0);
                    if has_ext {
                        out.push((data[pos + 1] & !0x18) | ((spatial_id & 3) << 3));
                    } else {
                        out.push((spatial_id & 3) << 3);
                    }
                    let hdr_end = pos + 1 + usize::from(has_ext);
                    if force_inter && matches!(obu_type, 3 | 6) && cur < end {
                        out.extend_from_slice(&data[hdr_end..cur]);
                        // Clear show_existing_frame=0, set frame_type=1 (INTER_FRAME, bits 6..5 = 01).
                        out.push((data[cur] & 0x1F) | 0x20);
                        out.extend_from_slice(&data[cur + 1..end]);
                    } else {
                        out.extend_from_slice(&data[hdr_end..end]);
                    }
                }
                pos = end;
            }
            out
        }

        fn mk_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + payload.len());
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(fourcc);
            out.extend_from_slice(payload);
            out
        }
        fn mk_full(fourcc: &[u8; 4], v: u8, f: [u8; 3], payload: &[u8]) -> Vec<u8> {
            let mut p = Vec::with_capacity(4 + payload.len());
            p.push(v);
            p.extend_from_slice(&f);
            p.extend_from_slice(payload);
            mk_box(fourcc, &p)
        }
        let build_avif =
            |payload: &[u8], a1op_idx: u8, lsel_id: u16, layer0_len: u32, layer1_len: u32| {
                let ftyp = mk_box(b"ftyp", b"avif\0\0\0\0avifmif1");
                let hdlr = mk_full(
                    b"hdlr",
                    0,
                    [0; 3],
                    &[
                        0, 0, 0, 0, b'p', b'i', b'c', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    ],
                );
                let pitm = mk_full(b"pitm", 0, [0; 3], &1u16.to_be_bytes());
                let infe = mk_full(b"infe", 2, [0; 3], &[0, 1, 0, 0, b'a', b'v', b'0', b'1', 0]);
                let mut iinf_p = vec![0u8, 1];
                iinf_p.extend_from_slice(&infe);
                let iinf = mk_full(b"iinf", 0, [0; 3], &iinf_p);
                let ispe = mk_full(b"ispe", 0, [0; 3], &[0, 0, 3, 0, 0, 0, 2, 0]); // 768x512
                let av1c = mk_box(b"av1C", &[0x81, 0x00, 0x0C, 0x00]); // 8-bit 4:2:0
                let a1op = mk_box(b"a1op", &[a1op_idx]);
                let lsel = mk_box(b"lsel", &lsel_id.to_be_bytes());
                let mut a1lx_p = vec![1u8]; // large=1 (u32 sizes)
                a1lx_p.extend_from_slice(&layer0_len.to_be_bytes());
                a1lx_p.extend_from_slice(&layer1_len.to_be_bytes());
                a1lx_p.extend_from_slice(&0u32.to_be_bytes());
                let a1lx = mk_box(b"a1lx", &a1lx_p);
                let ipco = mk_box(b"ipco", &[ispe, av1c, a1op, lsel, a1lx].concat());
                let ipma = mk_full(
                    b"ipma",
                    0,
                    [0; 3],
                    &[0, 0, 0, 1, 0, 1, 5, 0x81, 0x82, 0x83, 0x84, 0x05],
                );
                let iprp = mk_box(b"iprp", &[ipco, ipma].concat());
                let build_meta = |mdat_off: u32| {
                    let mut iloc_p = vec![0x44, 0x00, 0, 1];
                    iloc_p.extend_from_slice(&1u16.to_be_bytes());
                    iloc_p.extend_from_slice(&0u16.to_be_bytes());
                    iloc_p.extend_from_slice(&0u16.to_be_bytes());
                    iloc_p.extend_from_slice(&1u16.to_be_bytes());
                    iloc_p.extend_from_slice(&mdat_off.to_be_bytes());
                    iloc_p.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                    let iloc = mk_full(b"iloc", 1, [0; 3], &iloc_p);
                    mk_full(
                        b"meta",
                        0,
                        [0; 3],
                        &[hdlr.clone(), pitm.clone(), iloc, iinf.clone(), iprp.clone()].concat(),
                    )
                };
                let mdat_off = (ftyp.len() + build_meta(0).len() + 8) as u32;
                [ftyp, build_meta(mdat_off), mk_box(b"mdat", payload)].concat()
            };

        let mut combined = tag_obus_spatial(&obu0, 0, false);
        let layer0_len = combined.len() as u32;
        combined.extend_from_slice(&tag_obus_spatial(&obu1, 1, false));

        // 1. `a1op > 0` must return Unsupported rather than decoding operating point 0.
        let avif_op1 = build_avif(&combined, 1, 1, layer0_len, 0);
        let mut ffi_op1 = AvifDecoder::new(&avif_op1, &DecoderConfig::default()).unwrap();
        let err_op1 = ffi_op1.decode(&enough::Unstoppable).unwrap_err();
        assert!(
            matches!(err_op1.error(), Error::Unsupported(_)),
            "expected Unsupported for a1op > 0 on FFI AvifDecoder, got {err_op1}"
        );

        // 2. Dependent multi-layer (`lsel=1` non-keyframe) must return Unsupported on FFI decoder.
        //    Use `colors-animated-8bpc.avif` (git-tracked, `reduced_still_picture_header = 0`).
        let anim = std::fs::read("zenavif-parse/tests/colors-animated-8bpc.avif").unwrap();
        let p_anim = zenavif_parse::AvifParser::from_bytes(&anim).unwrap();
        let obu_anim = p_anim.primary_data().unwrap();
        let mut dep_payload = tag_obus_spatial(&obu_anim, 0, false);
        let dep_l0 = dep_payload.len() as u32;
        dep_payload.extend_from_slice(&tag_obus_spatial(&obu_anim, 1, true));
        let avif_dep = build_avif(&dep_payload, 0, 1, dep_l0, 0);
        let mut ffi_dep = AvifDecoder::new(&avif_dep, &DecoderConfig::default()).unwrap();
        let err_dep = ffi_dep.decode(&enough::Unstoppable).unwrap_err();
        assert!(
            matches!(err_dep.error(), Error::Unsupported(_)),
            "expected Unsupported for dependent multi-layer on FFI AvifDecoder, got {err_dep}"
        );

        // 3. Independent 2-layer (`kodim03` at sid=0 + `kodim23` keyframe at sid=1, `a1op=0, lsel=1`):
        //    FFI `AvifDecoder` must strip layer 0 and decode layer 1 (`kodim23`) bit-identically to
        //    both `ManagedAvifDecoder` and standalone `kodim23` (and distinct from `kodim03`).
        let avif = build_avif(&combined, 0, 1, layer0_len, 0);
        let mut managed = crate::ManagedAvifDecoder::new(&avif, &DecoderConfig::default()).unwrap();
        let managed_px = managed.decode(&enough::Unstoppable).unwrap();
        let mut ffi = AvifDecoder::new(&avif, &DecoderConfig::default()).unwrap();
        let ffi_px = ffi.decode(&enough::Unstoppable).unwrap();
        let mut ref_k23 = crate::ManagedAvifDecoder::new(&v1, &DecoderConfig::default()).unwrap();
        let ref_px = ref_k23.decode(&enough::Unstoppable).unwrap();
        assert_eq!(
            (ffi_px.width(), ffi_px.height()),
            (managed_px.width(), managed_px.height())
        );
        let fv = ffi_px.as_view();
        let mv = managed_px.as_view();
        let rv = ref_px.as_view();
        for y in 0..ffi_px.height() {
            assert_eq!(fv.row(y), mv.row(y), "managed parity row {y} mismatch");
            assert_eq!(fv.row(y), rv.row(y), "kodim23 parity row {y} mismatch");
        }

        // 4. Truncated `a1lx` (`layer_sizes` stops at `layer0_len`, leaving only visible layer 0)
        //    must error rather than decoding layer 0 as if it were `lsel=1`.
        let avif_trunc = build_avif(&combined, 0, 1, layer0_len - 4, 4);
        let mut ffi_trunc = AvifDecoder::new(&avif_trunc, &DecoderConfig::default()).unwrap();
        let err_trunc = ffi_trunc.decode(&enough::Unstoppable).unwrap_err();
        assert!(
            matches!(err_trunc.error(), Error::Decode { .. }),
            "expected Decode error for truncated a1lx leaving layer 0, got {err_trunc}"
        );
    }
}
