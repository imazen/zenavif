//! Metadata derivation: everything that answers a question about the image
//! without producing pixels.
//!
//! H.273 matrix resolution, [`ImageInfo`] construction (both from a decoded
//! frame and decode-free via [`ManagedAvifDecoder::probe_info`]), gain-map
//! extraction, and the small container-query accessors.

use super::ManagedAvifDecoder;
use super::cicp_map::{color_fields_from_container, convert_chroma_sampling};
use crate::error::{Error, Result};
use crate::image::{
    ChromaSampling, ColorPrimaries, ColorRange, ImageInfo, MatrixCoefficients,
    TransferCharacteristics,
};
use rav1d_safe::{Frame, PixelLayout};

/// Which independently coded image owns the properties used for conversion.
#[derive(Clone, Copy)]
pub(crate) enum MetadataSource {
    Primary,
    Animation,
}

impl ManagedAvifDecoder {
    pub(super) fn color_info_for(
        &self,
        source: MetadataSource,
    ) -> Option<&zenavif_parse::ColorInformation> {
        match source {
            MetadataSource::Primary => self.parser.color_info(),
            MetadataSource::Animation => self.parser.animation_color_info(),
        }
    }

    pub(super) fn nclx_info_for(
        &self,
        source: MetadataSource,
    ) -> Option<&zenavif_parse::ColorInformation> {
        match source {
            MetadataSource::Primary => self.parser.nclx_color_info(),
            MetadataSource::Animation => self.parser.animation_nclx_color_info(),
        }
    }

    pub(super) fn color_fields_for(
        &self,
        source: MetadataSource,
        fallback_primaries: ColorPrimaries,
        fallback_transfer: TransferCharacteristics,
    ) -> (ColorPrimaries, TransferCharacteristics, Option<Vec<u8>>) {
        color_fields_from_container(
            self.nclx_info_for(source),
            self.color_info_for(source),
            fallback_primaries,
            fallback_transfer,
        )
    }

    /// EXIF for `source`, or `None` when the EXIF item is absent or
    /// malformed. A malformed EXIF item (e.g. its 4-byte offset runs past
    /// the item's end) is dropped rather than failing the decode — the same
    /// rule `probe_info` has always applied (imazen/zenavif#63).
    pub(super) fn exif_for(&self, source: MetadataSource) -> Option<Vec<u8>> {
        let value = match source {
            MetadataSource::Primary => self.parser.exif(),
            MetadataSource::Animation => self.parser.animation_exif(),
        };
        value.and_then(|r| r.ok()).map(|v| v.into_owned())
    }

    pub(super) fn xmp_for(&self, source: MetadataSource) -> Result<Option<Vec<u8>>> {
        let value = match source {
            MetadataSource::Primary => self.parser.xmp(),
            MetadataSource::Animation => self.parser.animation_xmp(),
        };
        value
            .transpose()
            .map(|v| v.map(|v| v.into_owned()))
            .map_err(|e| e.map_error(Error::Parse))
    }

    pub(super) fn premultiplied_for(&self, source: MetadataSource) -> bool {
        match source {
            MetadataSource::Primary => self.parser.premultiplied_alpha(),
            MetadataSource::Animation => {
                self.parser.animation_premultiplied_alpha().unwrap_or(false)
            }
        }
    }

    /// Build ImageInfo from a decoded primary frame and parser metadata.
    ///
    /// Factored out of `convert_to_image` for reuse by `decode_to_strip_converter`.
    // WIP: used by decode_to_strip_converter above
    #[allow(dead_code)]
    pub(super) fn build_image_info(&self, primary: &Frame, has_alpha: bool) -> Result<ImageInfo> {
        let width = primary.width() as usize;
        let height = primary.height() as usize;
        let bit_depth = primary.bit_depth();
        let layout = primary.pixel_layout();

        let raw = primary.raw_color_info();
        let matrix_coefficients = MatrixCoefficients(raw.matrix_coefficients);
        let color_range = if raw.full_range {
            ColorRange::Full
        } else {
            ColorRange::Limited
        };

        let (color_primaries, transfer_characteristics, icc_profile) = self.color_fields_for(
            MetadataSource::Primary,
            ColorPrimaries(raw.primaries),
            TransferCharacteristics(raw.transfer_characteristics),
        );

        Ok(ImageInfo {
            width: width as u32,
            height: height as u32,
            bit_depth,
            has_alpha,
            premultiplied_alpha: self.parser.premultiplied_alpha(),
            monochrome: matches!(layout, PixelLayout::I400),
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            color_range,
            chroma_sampling: convert_chroma_sampling(layout),
            icc_profile,
            rotation: self.parser.rotation().cloned(),
            mirror: self.parser.mirror().cloned(),
            clean_aperture: self.parser.clean_aperture().cloned(),
            pixel_aspect_ratio: self.parser.pixel_aspect_ratio().cloned(),
            content_light_level: self.parser.content_light_level().cloned(),
            mastering_display: self.parser.mastering_display().cloned(),
            exif: self
                .parser
                .exif()
                .and_then(|r| r.ok())
                .map(|c| c.into_owned()),
            xmp: self
                .parser
                .xmp()
                .and_then(|r| r.ok())
                .map(|c| c.into_owned()),
            gain_map: self.extract_gain_map(),
            depth_map: self.extract_depth_map(),
        })
    }

    /// Opt in to native grayscale output for alpha-free monochrome
    /// images (zencodec adapter negotiation; see `convert_*_monochrome_gray`).
    pub(crate) fn set_native_gray(&mut self, on: bool) {
        self.native_gray = on;
    }

    /// Probe image metadata without decoding pixels.
    ///
    /// Uses the AVIF container parser and AV1 sequence header to extract
    /// dimensions, color info, ICC profile, EXIF, XMP, orientation, and HDR metadata.
    /// Does NOT do full AV1 frame decoding.
    pub fn probe_info(&self) -> Result<ImageInfo> {
        if self.parser.overlay_config().is_none() && self.parser.grid_config().is_none() {
            let primary_data = self
                .parser
                .primary_data()
                .map_err(|e| e.map_error(Error::Parse))?;
            if primary_data.is_empty() && self.parser.animation_info().is_some() {
                return self.probe_animation_info();
            }
        }
        // Get dimensions from overlay config, grid config, or AV1 sequence header.
        let (width, height) = if let Some(ovl) = self.parser.overlay_config() {
            (ovl.output_width, ovl.output_height)
        } else if let Some(grid) = self.parser.grid_config() {
            (grid.output_width, grid.output_height)
        } else if (self.parser.operating_point().is_some()
            || self
                .parser
                .layer_selector()
                .is_some_and(|l| l.layer_id != 0xFFFF))
            && let Some(ispe) = self.parser.spatial_extents()
        {
            (ispe.width, ispe.height)
        } else {
            let primary_data = self
                .parser
                .primary_data()
                .map_err(|e| e.map_error(Error::Parse))?;
            let meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(&primary_data)
                .map_err(|e| e.map_error(Error::Parse))?;
            (meta.max_frame_width.get(), meta.max_frame_height.get())
        };

        let has_alpha = if let Some(ovl) = self.parser.overlay_config() {
            self.parser.alpha_data().is_some()
                || ovl.canvas_fill_value[3] < u16::MAX
                || (0..self.parser.overlay_layer_count()).any(|i| {
                    self.parser
                        .overlay_layer(i)
                        .is_some_and(|l| l.alpha_data().is_some() || l.alpha_tile_data(0).is_some())
                })
        } else {
            self.parser.alpha_metadata().is_some()
        };

        // AV1 config for bit depth and chroma sampling (aggregating overlay layers without
        // synthesizing a fake AV1Config property).
        let (ovl_depth, ovl_chroma) = if self.parser.is_overlay() {
            crate::overlay::overlay_composite_depth_and_chroma(
                self.parser.av1_config(),
                (0..self.parser.overlay_layer_count()).map(|i| {
                    self.parser
                        .overlay_layer(i)
                        .and_then(|l| l.av1_config().or_else(|| l.tile_av1_config()).cloned())
                        .map(std::borrow::Cow::Owned)
                }),
            )
        } else {
            (None, None)
        };
        let bit_depth = ovl_depth
            .or_else(|| self.parser.av1_config().map(|c| c.bit_depth))
            .unwrap_or(8);

        let (color_primaries, transfer_characteristics, icc_profile) = self.color_fields_for(
            MetadataSource::Primary,
            ColorPrimaries::BT709,
            TransferCharacteristics::SRGB,
        );
        let (matrix_coefficients, color_range) = match self.parser.nclx_color_info() {
            Some(zenavif_parse::ColorInformation::Nclx {
                matrix_coefficients,
                full_range,
                ..
            }) => (
                MatrixCoefficients(
                    u8::try_from(*matrix_coefficients).unwrap_or(MatrixCoefficients::UNKNOWN.0),
                ),
                if *full_range {
                    ColorRange::Full
                } else {
                    ColorRange::Limited
                },
            ),
            _ => (MatrixCoefficients::BT601, ColorRange::Full),
        };

        let chroma_sampling = ovl_chroma
            .or_else(|| {
                self.parser.av1_config().map(|c| {
                    if c.monochrome {
                        ChromaSampling::Monochrome
                    } else if c.chroma_subsampling_x != 0 && c.chroma_subsampling_y != 0 {
                        ChromaSampling::Cs420
                    } else if c.chroma_subsampling_x != 0 {
                        ChromaSampling::Cs422
                    } else {
                        ChromaSampling::Cs444
                    }
                })
            })
            .unwrap_or(ChromaSampling::Cs420);

        let tx_chroma = if self.parser.is_overlay() {
            ChromaSampling::Cs444
        } else {
            chroma_sampling
        };
        let (width, height) = crate::overlay::apply_transforms_to_dims(
            width,
            height,
            self.parser.pre_transforms(),
            tx_chroma,
            self.apply_clean_aperture,
        )?;
        let (width, height, _) = crate::clap::CleanApertureCrop::resolve_dims(
            width,
            height,
            self.parser.clean_aperture().copied(),
            tx_chroma,
            self.apply_clean_aperture,
        )?;

        Ok(ImageInfo {
            width,
            height,
            bit_depth,
            has_alpha,
            premultiplied_alpha: self.parser.premultiplied_alpha(),
            monochrome: chroma_sampling == ChromaSampling::Monochrome,
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            color_range,
            chroma_sampling,
            icc_profile,
            rotation: self.parser.rotation().cloned(),
            mirror: self.parser.mirror().cloned(),
            clean_aperture: self.parser.clean_aperture().cloned(),
            pixel_aspect_ratio: self.parser.pixel_aspect_ratio().cloned(),
            content_light_level: self.parser.content_light_level().cloned(),
            mastering_display: self.parser.mastering_display().cloned(),
            exif: self
                .parser
                .exif()
                .and_then(|r| r.ok())
                .map(|c| c.into_owned()),
            xmp: self
                .parser
                .xmp()
                .and_then(|r| r.ok())
                .map(|c| c.into_owned()),
            gain_map: self.extract_gain_map(),
            depth_map: self.extract_depth_map(),
        })
    }

    /// Probe primary (single-frame or grid) metadata for the FFI decoder (`unsafe-asm`),
    /// deriving bitstream fields from `primary_metadata()` or tile 0 for grids.
    #[cfg(feature = "unsafe-asm")]
    pub(crate) fn probe_ffi_info(
        parser: &zenavif_parse::AvifParser<'_>,
        apply_clean_aperture: bool,
    ) -> Result<ImageInfo> {
        let (width, height, metadata) = if let Some(grid) = parser.grid_config() {
            let tile0 = parser.tile_data(0).map_err(|e| e.map_error(Error::Parse))?;
            let meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(&tile0)
                .map_err(|e| e.map_error(Error::Parse))?;
            (grid.output_width, grid.output_height, meta)
        } else {
            let meta = parser
                .primary_metadata()
                .map_err(|e| e.map_error(Error::Parse))?;
            (
                meta.max_frame_width.get(),
                meta.max_frame_height.get(),
                meta,
            )
        };

        let cs = metadata.chroma_subsampling;
        let chroma_sampling = if metadata.monochrome {
            ChromaSampling::Monochrome
        } else if cs.horizontal && cs.vertical {
            ChromaSampling::Cs420
        } else if cs.horizontal {
            ChromaSampling::Cs422
        } else {
            ChromaSampling::Cs444
        };

        let (color_primaries, transfer_characteristics, icc_profile) = color_fields_from_container(
            parser.nclx_color_info(),
            parser.color_info(),
            ColorPrimaries(metadata.color_primaries),
            TransferCharacteristics(metadata.transfer_characteristics),
        );

        let tx_chroma = if parser.is_overlay() {
            ChromaSampling::Cs444
        } else {
            chroma_sampling
        };
        let (width, height) = crate::overlay::apply_transforms_to_dims(
            width,
            height,
            parser.pre_transforms(),
            tx_chroma,
            apply_clean_aperture,
        )?;
        let (width, height, _) = crate::clap::CleanApertureCrop::resolve_dims(
            width,
            height,
            parser.clean_aperture().copied(),
            tx_chroma,
            apply_clean_aperture,
        )?;

        Ok(ImageInfo {
            width,
            height,
            bit_depth: metadata.bit_depth,
            has_alpha: parser.alpha_data().is_some(),
            premultiplied_alpha: parser.premultiplied_alpha(),
            monochrome: metadata.monochrome,
            color_primaries,
            transfer_characteristics,
            matrix_coefficients: MatrixCoefficients(metadata.matrix_coefficients),
            color_range: if metadata.full_range {
                ColorRange::Full
            } else {
                ColorRange::Limited
            },
            chroma_sampling,
            icc_profile,
            rotation: parser.rotation().cloned(),
            mirror: parser.mirror().cloned(),
            clean_aperture: parser.clean_aperture().cloned(),
            pixel_aspect_ratio: parser.pixel_aspect_ratio().cloned(),
            content_light_level: parser.content_light_level().cloned(),
            mastering_display: parser.mastering_display().cloned(),
            exif: parser.exif().and_then(|r| r.ok()).map(|c| c.into_owned()),
            xmp: parser.xmp().and_then(|r| r.ok()).map(|c| c.into_owned()),
            gain_map: extract_gain_map_from_parser(parser),
            depth_map: extract_depth_map_from_parser(parser),
        })
    }

    /// Probe the animation color track independently of its optional poster.
    pub fn probe_animation_info(&self) -> Result<ImageInfo> {
        let source = MetadataSource::Animation;
        let track = self
            .parser
            .animation_info()
            .ok_or_else(|| whereat::at!(Error::InvalidParameters("not an animated AVIF".into())))?;
        let frame = self
            .parser
            .frame(0)
            .map_err(|e| e.map_error(Error::Parse))?;
        let meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(&frame.data)
            .map_err(|e| e.map_error(Error::Parse))?;
        let (width, height) = (meta.max_frame_width.get(), meta.max_frame_height.get());
        let has_alpha = track.has_alpha;
        let bit_depth = meta.bit_depth;

        let (color_primaries, transfer_characteristics, icc_profile) = self.color_fields_for(
            source,
            ColorPrimaries(meta.color_primaries),
            TransferCharacteristics(meta.transfer_characteristics),
        );
        let matrix_coefficients = MatrixCoefficients(meta.matrix_coefficients);
        let color_range = if meta.full_range {
            ColorRange::Full
        } else {
            ColorRange::Limited
        };

        let chroma_sampling = if meta.monochrome {
            ChromaSampling::Monochrome
        } else if meta.chroma_subsampling.horizontal && meta.chroma_subsampling.vertical {
            ChromaSampling::Cs420
        } else if meta.chroma_subsampling.horizontal {
            ChromaSampling::Cs422
        } else {
            ChromaSampling::Cs444
        };

        Ok(ImageInfo {
            width,
            height,
            bit_depth,
            has_alpha,
            premultiplied_alpha: self.premultiplied_for(source),
            monochrome: chroma_sampling == ChromaSampling::Monochrome,
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            color_range,
            chroma_sampling,
            icc_profile,
            rotation: track.spatial.rotation,
            mirror: track.spatial.mirror,
            clean_aperture: track.spatial.clean_aperture,
            pixel_aspect_ratio: track.spatial.pixel_aspect_ratio,
            content_light_level: track.hdr.content_light_level,
            mastering_display: track.hdr.mastering_display,
            exif: self.exif_for(source),
            xmp: self.xmp_for(source)?,
            gain_map: self.extract_gain_map(),
            depth_map: self.extract_depth_map(),
        })
    }

    /// Animation metadata from the AVIF container, if this is an animated AVIF.
    #[allow(dead_code)] // Used by codec.rs when `zencodec` feature is enabled.
    pub(crate) fn animation_info(&self) -> Option<zenavif_parse::AnimationInfo> {
        self.parser.animation_info()
    }

    /// Extract the gain map from the AVIF container, if present.
    ///
    /// Bundles gain_map_metadata, gain_map_data, and gain_map_color_info from
    /// the parser into a single [`AvifGainMap`](crate::image::AvifGainMap).
    pub(super) fn extract_gain_map(&self) -> Option<crate::image::AvifGainMap> {
        extract_gain_map_from_parser(&self.parser)
    }

    /// Extract the depth auxiliary image bundle, if the container has one
    /// (`auxl`-linked item with the MPEG-B depth `auxC` URN). Mirrors
    /// [`extract_gain_map`](Self::extract_gain_map) (imazen/zenavif#58).
    pub(super) fn extract_depth_map(&self) -> Option<crate::image::AvifDepthMap> {
        extract_depth_map_from_parser(&self.parser)
    }

    /// Whether this image is a grid (tiled) image.
    #[allow(dead_code)]
    pub(crate) fn is_grid(&self) -> bool {
        self.parser.grid_config().is_some()
    }

    /// Whether this image is an `iovl` overlay item.
    #[allow(dead_code)]
    pub(crate) fn is_overlay(&self) -> bool {
        self.parser.is_overlay()
    }

    /// Earlier `iden` transform steps preceding outer `clap`/`irot`/`imir`.
    #[allow(dead_code)]
    pub(crate) fn pre_transforms(&self) -> &[zenavif_parse::ItemTransform] {
        self.parser.pre_transforms()
    }

    /// Grid configuration, if this is a grid image.
    #[allow(dead_code)]
    pub(crate) fn grid_config(&self) -> Option<zenavif_parse::GridConfig> {
        self.parser.grid_config().cloned()
    }
}

/// Extract the gain map bundle from a parsed [`zenavif_parse::AvifParser`], if present.
pub(crate) fn extract_gain_map_from_parser(
    parser: &zenavif_parse::AvifParser<'_>,
) -> Option<crate::image::AvifGainMap> {
    let metadata = parser.gain_map_metadata()?.clone();
    let data = parser.gain_map_data()?.ok()?.into_owned();
    let alt_color_info = parser.gain_map_color_info().cloned();
    Some(crate::image::AvifGainMap {
        metadata,
        gain_map_data: data,
        alt_color_info,
    })
}

/// Extract the depth auxiliary image bundle from a parsed [`zenavif_parse::AvifParser`], if present.
pub(crate) fn extract_depth_map_from_parser(
    parser: &zenavif_parse::AvifParser<'_>,
) -> Option<crate::image::AvifDepthMap> {
    let dm = parser.depth_map()?.ok()?;
    Some(crate::image::AvifDepthMap { data: dm.data })
}
