//! [`AvifEncodeJob`] — the per-operation encode job. It captures metadata,
//! policy and limits, then lowers all of it (resolved colour carrier, HDR
//! CLL/MDCV, orientation boxes, threading policy) onto the native
//! [`crate::EncoderConfig`] when building an encoder or animation encoder.

use std::sync::Arc;

use whereat::At;
use zencodec::ColorAuthority;
use zencodec::{CodecError, Metadata, ResourceLimits};

use super::anim_encoder::AvifAnimationFrameEncoder;
use super::encode_config::{AVIF_ENCODE_CAPABILITIES, AvifEncoderConfig};
use super::encoder::AvifEncoder;
use super::orientation::orientation_to_avif;
use super::threads::policy_to_threads;

/// Per-operation AVIF encode job.
#[cfg(feature = "encode")]
pub struct AvifEncodeJob {
    pub(super) config: AvifEncoderConfig,
    /// Cancellation and progress control, retained for the encoders.
    pub(super) pulse: Option<zencodec::SharedPulse>,
    pub(super) exif: Option<Arc<[u8]>>,
    pub(super) icc_profile: Option<Arc<[u8]>>,
    pub(super) xmp: Option<Arc<[u8]>>,
    pub(super) limits: ResourceLimits,
    pub(super) cicp: Option<zencodec::Cicp>,
    pub(super) content_light_level: Option<zenpixels::hdr::ContentLightLevel>,
    pub(super) mastering_display: Option<zenpixels::hdr::MasteringDisplay>,
    /// `irot`/`imir` for the animation encoder.
    pub(super) rotation: Option<u8>,
    pub(super) mirror: Option<u8>,
    /// Applied to a still's pixels at encode (see [`AvifEncoder`]).
    pub(super) orientation: zencodec::Orientation,
    pub(super) orientation_mode: Option<zencodec::encode::EncodeOrientation>,
    pub(super) policy: Option<zencodec::encode::EncodePolicy>,
    pub(super) required_metadata: Option<Metadata>,
    pub(super) canvas_size: Option<(u32, u32)>,
    pub(super) loop_count: Option<Option<u32>>,
}

#[cfg(feature = "encode")]
impl AvifEncodeJob {
    fn orientation_plan(&self) -> Option<zencodec::encode::OrientationPlan> {
        use zencodec::encode::{EncodeOrientation, OrientationPlan};
        match self.orientation_mode {
            Some(EncodeOrientation::PreserveStored) => {
                Some(OrientationPlan::preserved(self.orientation))
            }
            Some(EncodeOrientation::Bake) => Some(OrientationPlan::baked(self.orientation)),
            None if self.config.inner.rotation.is_none() && self.config.inner.mirror.is_none() => {
                Some(OrientationPlan::baked(self.orientation))
            }
            _ => None,
        }
    }

    /// Set EXIF metadata to embed in the encoded AVIF.
    #[must_use]
    pub fn with_exif(mut self, exif: impl Into<Arc<[u8]>>) -> Self {
        self.exif = Some(exif.into());
        self
    }
}

#[cfg(feature = "encode")]
impl zencodec::encode::EncodeJob for AvifEncodeJob {
    type Error = At<CodecError>;
    type Enc = AvifEncoder;
    type AnimationFrameEnc = AvifAnimationFrameEncoder;

    fn with_pulse(mut self, pulse: zencodec::SharedPulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    fn with_unfiltered_metadata(mut self, meta: Metadata) -> Self {
        if let Some(exif) = meta.exif {
            self.exif = Some(exif);
        }
        if let Some(icc) = meta.icc_profile {
            self.icc_profile = Some(icc);
        }
        if let Some(xmp) = meta.xmp {
            self.xmp = Some(xmp);
        }
        if let Some(cicp) = meta.cicp {
            self.cicp = Some(cicp);
        }
        if let Some(cll) = meta.content_light_level {
            self.content_light_level = Some(cll);
        }
        if let Some(mdcv) = meta.mastering_display {
            self.mastering_display = Some(mdcv);
        }
        // A still bakes the orientation into its pixels (`AvifEncoder`); the
        // animation encoder still maps it to `irot`/`imir`.
        self.orientation = meta.orientation;
        let (rotation, mirror) = orientation_to_avif(meta.orientation);
        self.rotation = rotation;
        self.mirror = mirror;
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    fn try_set_metadata_policy(
        &mut self,
        meta: Metadata,
        policy: zencodec::MetadataPolicy,
    ) -> Result<(), zencodec::encode::BoxedError> {
        let meta = zenmeta::metadata::filter(&meta, &policy);
        if meta.diffuse_white.is_some()
            || meta.mastering_display.is_some()
            || meta.orientation != zencodec::Orientation::Identity
            || meta.icc_profile.as_deref().is_some_and(|icc| {
                !matches!(&icc.get(36..40), Some(signature) if *signature == b"acsp")
                    || !matches!(
                        zenpixels::IccColorSpace::from_icc(icc),
                        Some(zenpixels::IccColorSpace::Rgb | zenpixels::IccColorSpace::Gray)
                    )
            })
        {
            let error: At<CodecError> = crate::Error::UnsupportedOperation(
                zencodec::UnsupportedOperation::MetadataRetention,
            )
            .into();
            return Err(Box::new(error));
        }

        self.exif = meta.exif.clone();
        self.xmp = meta.xmp.clone();
        self.icc_profile = meta.icc_profile.clone();
        self.cicp = meta.cicp;
        self.content_light_level = meta.content_light_level;
        self.mastering_display = None;
        self.orientation = zencodec::Orientation::Identity;
        self.rotation = None;
        self.mirror = None;
        let config = &mut self.config.inner;
        config.exif = None;
        config.xmp = None;
        config.icc_profile = None;
        config.content_light_level = None;
        config.mastering_display = None;
        config.rotation = None;
        config.mirror = None;
        config.color_primaries = None;
        config.transfer_characteristics = None;
        self.required_metadata = Some(meta);
        Ok(())
    }

    fn try_set_policy(
        &mut self,
        policy: zencodec::encode::EncodePolicy,
    ) -> Result<(), zencodec::UnsupportedOperation> {
        use zencodec::encode::EncodePolicy;
        let mut admitted = EncodePolicy::none();
        admitted.color = policy.color;
        admitted.embed_icc = policy.embed_icc;
        admitted.embed_exif = policy.embed_exif;
        admitted.embed_xmp = policy.embed_xmp;
        if admitted != policy {
            return Err(zencodec::UnsupportedOperation::EncodePolicy);
        }
        self.policy = Some(policy);
        Ok(())
    }

    fn try_set_orientation_mode(
        &mut self,
        mode: zencodec::encode::EncodeOrientation,
    ) -> Result<(), zencodec::UnsupportedOperation> {
        use zencodec::encode::EncodeOrientation;
        match mode {
            EncodeOrientation::PreserveStored | EncodeOrientation::Bake => {
                self.orientation_mode = Some(mode);
                Ok(())
            }
            _ => Err(zencodec::UnsupportedOperation::EncodeOrientation),
        }
    }

    fn plan_encode(
        &self,
        declaration: &zencodec::encode::EncodeDeclaration,
    ) -> Result<zencodec::encode::EncodePlan, zencodec::encode::BoxedError> {
        if self.required_metadata.is_some()
            || !super::declared::color_supported(&self.config.inner)
            || self.icc_profile.is_some()
            || self.cicp.is_some_and(|c| c != zencodec::Cicp::SRGB)
        {
            return Err(Box::new(super::declared::refusal(
                zencodec::UnsupportedOperation::EncodePlanning,
            )));
        }
        let orientation = self.orientation_plan();
        let applied = if matches!(
            self.orientation_mode,
            Some(zencodec::encode::EncodeOrientation::PreserveStored)
        ) {
            zencodec::Orientation::Identity
        } else {
            self.orientation
        };
        super::declared::plan(declaration, orientation, applied, &self.limits)
            .map_err(|e| Box::new(e) as zencodec::encode::BoxedError)
    }

    fn encoder(self) -> Result<AvifEncoder, At<CodecError>> {
        if self.required_metadata.is_some() && self.orientation != zencodec::Orientation::Identity {
            return Err(crate::Error::UnsupportedOperation(
                zencodec::UnsupportedOperation::MetadataRetention,
            )
            .into());
        }
        let planned_orientation = self.orientation_plan();
        let mut config = self.config.inner.clone();
        // Resolve the color *description* (ICC vs CICP code points) through
        // zencodec's `resolve_color_emit` — the single source of truth for which
        // color carrier we emit. It reconciles a caller-supplied CICP / ICC
        // against AVIF's capabilities under the job's ColorEmitPolicy. The
        // returned CICP (if any) is lowered to AVIF's nclx carrier (all three
        // axes, so the matrix stays consistent); the ICC disposition picks the
        // bytes to embed. This subsumes the old "apply self.cicp verbatim".
        let AvifColorCarriers {
            cicp: plan_cicp,
            icc: mut plan_icc,
        } = resolve_avif_color(self.cicp, self.icc_profile.clone(), self.policy.as_ref())
            .map_err(CodecError::of)?;
        if self.required_metadata.is_some() {
            plan_icc = self.icc_profile;
        }
        if let Some(cicp) = plan_cicp {
            config = apply_cicp_to_config(config, cicp);
        }
        // Apply HDR metadata from Metadata
        if let Some(cll) = self.content_light_level {
            config = config.content_light_level(
                cll.max_content_light_level,
                cll.max_frame_average_light_level,
            );
        }
        if let Some(mdcv) = self.mastering_display {
            // ST 2086 (the mdcv box): f32 CIE xy (0.0–1.0) → 0.00002 units
            // (×50000), u16, stored verbatim by ravif/the box; the decoder
            // reads ×0.00002. (Was ×65535 — off by 1.31× vs spec, and broke
            // round-trip against our own decoder.)
            let xy_to_u16 = |v: f32| (v * 50000.0 + 0.5) as u16;
            config = config.mastering_display(crate::MasteringDisplayConfig {
                // zencodec RGB order -> ST 2086 green, blue, red wire order.
                primaries: [
                    (
                        xy_to_u16(mdcv.primaries_xy[1][0]),
                        xy_to_u16(mdcv.primaries_xy[1][1]),
                    ),
                    (
                        xy_to_u16(mdcv.primaries_xy[2][0]),
                        xy_to_u16(mdcv.primaries_xy[2][1]),
                    ),
                    (
                        xy_to_u16(mdcv.primaries_xy[0][0]),
                        xy_to_u16(mdcv.primaries_xy[0][1]),
                    ),
                ],
                white_point: (
                    xy_to_u16(mdcv.white_point_xy[0]),
                    xy_to_u16(mdcv.white_point_xy[1]),
                ),
                // ST 2086: cd/m² → 0.0001 units (×10000). (Was ×256.)
                max_luminance: (mdcv.max_luminance * 10000.0 + 0.5) as u32,
                // ST 2086: cd/m² → 0.0001 units (×10000). (Was ×16384.)
                min_luminance: (mdcv.min_luminance * 10000.0 + 0.5) as u32,
            });
        }
        // A still writes upright pixels and orientation 1 rather than
        // `irot`/`imir`: several readers ignore `irot`, and `imir`'s axis
        // reads opposite ways in the 2017 and 2022 HEIF editions
        // (imazen/zencodec#132). The EXIF and XMP tags are rewritten to 1 so
        // no reader rotates the upright pixels again.
        let orientation = match self.orientation_mode {
            Some(zencodec::encode::EncodeOrientation::PreserveStored) => {
                // Metadata is authoritative for an explicit common request,
                // including identity: clear conflicting native overrides.
                config.rotation = self.rotation;
                config.mirror = self.mirror;
                zencodec::Orientation::Identity
            }
            Some(zencodec::encode::EncodeOrientation::Bake) => {
                config.rotation = None;
                config.mirror = None;
                self.orientation
            }
            _ => self.orientation,
        };
        let mut exif = self.exif;
        let mut xmp = self.xmp;
        if orientation != zencodec::Orientation::Identity {
            if let Some(e) = &exif
                && zencodec::helpers::parse_exif_orientation(e)
                    .is_some_and(|o| o != zencodec::Orientation::Identity)
                && let Some(fixed) =
                    zencodec::helpers::set_exif_orientation(e, zencodec::Orientation::Identity)
            {
                exif = Some(fixed.into());
            }
            if let Some(x) = &xmp
                && let Some(fixed) = super::orientation::xmp_orientation_to_1(x)
            {
                xmp = Some(fixed.into());
            }
        }
        // Apply threading policy from ResourceLimits.
        // Skip Parallel — it means "use the ambient pool", so keep the codec's
        // own default rather than pinning a thread count. Dimensions are not
        // known yet here, so this only lowers the POLICY; the memory-budget
        // thread fit runs at encode time (`checked_config`), where it may pin
        // a lower count — including under Parallel — when the calibrated
        // estimate would exceed `max_memory_bytes` (or available RAM).
        if !matches!(self.limits.threading(), zencodec::ThreadingPolicy::Parallel) {
            let threads = policy_to_threads(self.limits.threading());
            if threads > 0 {
                config = config.threads(Some(threads as usize));
            }
            // threads == 0 only from future unknown variants; leave default
        }
        // Apply encode policy: suppress metadata the policy disallows.
        let exif = match self.policy {
            Some(ref p) if !p.resolve_exif(true) => None,
            _ => exif,
        };
        // `plan_icc` already encodes the keep/synthesize/drop decision from
        // resolve_color_emit. The coarse `embed_icc: Some(false)` gate is an
        // explicit caller override that can still suppress an otherwise-kept ICC.
        let icc_profile = match self.policy {
            Some(ref p) if !p.resolve_icc(true) => None,
            _ => plan_icc,
        };
        let xmp = match self.policy {
            Some(ref p) if !p.resolve_xmp(true) => None,
            _ => xmp,
        };
        Ok(AvifEncoder {
            planned_orientation,
            declaration: None,
            orientation,
            config,
            pulse: self.pulse,
            exif,
            icc_profile,
            xmp,
            limits: self.limits,
            caller_cicp: plan_cicp,
            required_metadata: self.required_metadata,
            threads_note: None,
        })
    }

    fn with_canvas_size(mut self, width: u32, height: u32) -> Self {
        self.canvas_size = Some((width, height));
        self
    }

    fn with_loop_count(mut self, count: Option<u32>) -> Self {
        self.loop_count = Some(count);
        self
    }

    fn animation_frame_encoder(self) -> Result<AvifAnimationFrameEncoder, At<CodecError>> {
        if self.required_metadata.is_some() {
            return Err(crate::Error::UnsupportedOperation(
                zencodec::UnsupportedOperation::MetadataRetention,
            )
            .into());
        }
        if matches!(
            self.orientation_mode,
            Some(zencodec::encode::EncodeOrientation::Bake)
        ) {
            // The animation encoder currently carries transforms; it cannot
            // promise per-frame baking. Refuse before any native encoder exists.
            return Err(CodecError::of(whereat::at!(
                crate::Error::UnsupportedOperation(
                    zencodec::UnsupportedOperation::EncodeOrientation
                )
            )));
        }
        let mut config = self.config.inner.clone();
        // Resolve color description the same way as the still path (single source
        // of truth): lower the resolved CICP to nclx and carry the resolved ICC.
        let AvifColorCarriers {
            cicp: plan_cicp,
            icc: plan_icc,
        } = resolve_avif_color(self.cicp, self.icc_profile, self.policy.as_ref())
            .map_err(CodecError::of)?;
        if let Some(cicp) = plan_cicp {
            config = apply_cicp_to_config(config, cicp);
        }
        // Apply HDR metadata
        if let Some(cll) = self.content_light_level {
            config = config.content_light_level(
                cll.max_content_light_level,
                cll.max_frame_average_light_level,
            );
        }
        if let Some(mdcv) = self.mastering_display {
            let xy_to_u16 = |v: f32| (v * 50000.0 + 0.5) as u16;
            config = config.mastering_display(crate::MasteringDisplayConfig {
                // zencodec RGB order -> ST 2086 green, blue, red wire order.
                primaries: [
                    (
                        xy_to_u16(mdcv.primaries_xy[1][0]),
                        xy_to_u16(mdcv.primaries_xy[1][1]),
                    ),
                    (
                        xy_to_u16(mdcv.primaries_xy[2][0]),
                        xy_to_u16(mdcv.primaries_xy[2][1]),
                    ),
                    (
                        xy_to_u16(mdcv.primaries_xy[0][0]),
                        xy_to_u16(mdcv.primaries_xy[0][1]),
                    ),
                ],
                white_point: (
                    xy_to_u16(mdcv.white_point_xy[0]),
                    xy_to_u16(mdcv.white_point_xy[1]),
                ),
                max_luminance: (mdcv.max_luminance * 10000.0 + 0.5) as u32,
                min_luminance: (mdcv.min_luminance * 10000.0 + 0.5) as u32,
            });
        }
        if matches!(
            self.orientation_mode,
            Some(zencodec::encode::EncodeOrientation::PreserveStored)
        ) {
            config.rotation = None;
            config.mirror = None;
        }
        if let Some(rot) = self.rotation {
            config = config.rotation(rot);
        }
        if let Some(mir) = self.mirror {
            config = config.mirror(mir);
        }
        // Apply threading policy (canvas dimensions are not known yet here;
        // the memory-budget thread fit runs in `finish_inner`, where it may
        // pin a lower count — including under Parallel).
        if !matches!(self.limits.threading(), zencodec::ThreadingPolicy::Parallel) {
            let threads = policy_to_threads(self.limits.threading());
            if threads > 0 {
                config = config.threads(Some(threads as usize));
            }
        }
        // Apply metadata
        let policy = self.policy.as_ref();
        if let Some(exif) = self.exif
            && policy.is_none_or(|p| p.resolve_exif(true))
        {
            config = config.exif(exif.to_vec());
        }
        if let Some(icc) = plan_icc
            && policy.is_none_or(|p| p.resolve_icc(true))
        {
            config = config.icc_profile(icc.to_vec());
        }
        if let Some(xmp) = self.xmp
            && policy.is_none_or(|p| p.resolve_xmp(true))
        {
            config = config.xmp(xmp.to_vec());
        }

        let (canvas_w, canvas_h) = match self.canvas_size {
            Some((w, h)) => (Some(w), Some(h)),
            None => (None, None),
        };

        Ok(AvifAnimationFrameEncoder {
            config,
            pulse: self.pulse,
            frames: Vec::new(),
            pixel_format: None,
            canvas_width: canvas_w,
            canvas_height: canvas_h,
            limits: self.limits,
            frame_count: 0,
            loop_count: self.loop_count.flatten(),
            timescale: 1000,
            timing: None,
            retained_bytes: 0,
            descriptor: None,
        })
    }
}

/// Carry source primaries and transfer onto the encoder. The source matrix
/// describes how source samples were interpreted; the output matrix belongs
/// to the backend's pixel conversion and any explicit native encoder setting.
#[cfg(feature = "encode")]
fn apply_cicp_to_config(
    config: crate::EncoderConfig,
    cicp: zencodec::Cicp,
) -> crate::EncoderConfig {
    config
        .color_primaries(cicp.color_primaries)
        .transfer_characteristics(cicp.transfer_characteristics)
}

pub(super) struct AvifColorCarriers {
    cicp: Option<zencodec::Cicp>,
    pub(super) icc: Option<Arc<[u8]>>,
}

/// Resolve which color description to emit for an AVIF encode, the single source
/// of truth for the color carrier.
///
/// Feeds a [`zencodec::SourceColor`] (built from the caller's CICP and/or ICC)
/// and AVIF's `AVIF_ENCODE_CAPABILITIES`
/// through [`zencodec::resolve_color_emit`] under the job's
/// [`ColorEmitPolicy`](zencodec::ColorEmitPolicy) (defaulting to
/// [`Balanced`](zencodec::ColorEmitPolicy::Balanced)). Returns:
///
/// - the CICP to write to nclx (`None` ⇒ leave the descriptor / encoder default),
/// - the ICC bytes to embed, materialized from the plan's
///   [`IccDisposition`](zencodec::IccDisposition):
///   [`KeepSource`](zencodec::IccDisposition::KeepSource) keeps the caller's
///   bytes, [`SynthesizeFrom`](zencodec::IccDisposition::SynthesizeFrom) fetches
///   a bundled profile for the primaries (sRGB ⇒ `None`, so nothing is embedded),
///   and [`Drop`](zencodec::IccDisposition::Drop) emits no ICC.
///
/// Channel count is left unset here: pixels aren't known yet at job-build time,
/// and the resolver's grayscale path still fires off an ICC that declares gray.
#[cfg(feature = "encode")]
pub(super) fn resolve_avif_color(
    cicp: Option<zencodec::Cicp>,
    icc: Option<Arc<[u8]>>,
    policy: Option<&zencodec::encode::EncodePolicy>,
) -> crate::error::Result<AvifColorCarriers> {
    use zenpixels::{AlphaMode, Cicp, ColorSpace, IccColorSpace, RenderingIntent};
    use zenpixels_convert::icc_profiles::SynthesizedIcc;
    if cicp.is_none() && icc.is_none() {
        return Ok(AvifColorCarriers {
            cicp: None,
            icc: None,
        });
    }
    // The job describes color before native coding. The RGB projection has
    // no coded matrix or studio swing; the backend writes its actual values.
    let rgb = cicp.map(|c| Cicp::new(c.color_primaries, c.transfer_characteristics, 0, true));
    let mut src = zencodec::SourceColor::default();
    if let Some(c) = rgb {
        src = src.with_cicp(c).with_color_authority(ColorAuthority::Cicp);
    }
    if let Some(ref bytes) = icc {
        src = src
            .with_icc_profile(bytes.clone())
            .with_color_authority(ColorAuthority::Icc);
    }

    let emit_policy = policy
        .map(|p| p.resolve_color(zencodec::ColorEmitPolicy::Balanced))
        .unwrap_or(zencodec::ColorEmitPolicy::Balanced);

    let unrepresentable = |message: &'static str| whereat::at!(crate::Error::Unsupported(message));
    let color = if let Some(profile) = &icc {
        let channels = match IccColorSpace::from_icc(profile) {
            Some(IccColorSpace::Rgb) => 3,
            Some(IccColorSpace::Gray) => 1,
            _ => return Err(unrepresentable("unrecognized AVIF ICC color model")),
        };
        ColorSpace::Icc {
            profile: profile.clone(),
            color_channels: channels,
            intent: RenderingIntent::RelativeColorimetric,
            alpha: AlphaMode::None,
        }
    } else {
        let c = rgb.expect("the job supplied a color claim");
        // Preserve the native public CICP code space, including ancillary
        // H.273 values that the algebraic transfer/primaries enums cannot map.
        c.to_color_space(AlphaMode::None).unwrap_or_else(|_| {
            crate::pixel::native_spec(zenpixels::SampleLayout::RGB8)
                .color()
                .clone()
        })
    };
    let plan = zencodec::resolve_color_emit(&src, &color, &AVIF_ENCODE_CAPABILITIES, emit_policy)
        .map_err(|_| unrepresentable("AVIF carriers cannot express the requested color"))?;

    let icc_out = match plan.icc {
        zencodec::IccDisposition::KeepSource => icc,
        disposition @ (zencodec::IccDisposition::SynthesizeFrom(c)
        | zencodec::IccDisposition::SynthesizeGrayFrom(c)) => {
            let profile = if matches!(disposition, zencodec::IccDisposition::SynthesizeGrayFrom(_))
            {
                SynthesizedIcc::for_gray_cicp(c)
            } else {
                SynthesizedIcc::for_cicp(c)
            };
            match profile {
                SynthesizedIcc::Profile(bytes) => Some(Arc::from(bytes.as_ref())),
                _ if plan.cicp.is_some() => None,
                _ => return Err(unrepresentable("AVIF requires an unavailable ICC profile")),
            }
        }
        zencodec::IccDisposition::Drop => None,
        // IccDisposition is #[non_exhaustive]; a future variant defaults to not
        // embedding an ICC (safe — nclx still carries the color).
        _ => return Err(unrepresentable("unrecognized ICC emission disposition")),
    };

    Ok(AvifColorCarriers {
        cicp: plan.cicp,
        icc: icc_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Measured defaults (imazen/zencodec#132): vips and ImageMagick act only
    /// on an AVIF `prof`, so a wide-gamut source keeps an ICC next to the nclx.
    #[cfg(feature = "encode")]
    #[test]
    fn wide_gamut_keeps_an_icc_next_to_nclx() {
        let p3 = zencodec::Cicp::DISPLAY_P3;
        // CICP only: an ICC is synthesized to go with the nclx.
        let AvifColorCarriers { cicp, icc } = resolve_avif_color(Some(p3), None, None).unwrap();
        assert_eq!(cicp, Some(p3));
        assert!(icc.is_some(), "a P3 nclx needs a companion ICC");
        // A source ICC is kept, not dropped as redundant.
        let source: Arc<[u8]> = Arc::from(
            zenpixels_convert::icc_profiles::DISPLAY_P3_V4
                .to_vec()
                .into_boxed_slice(),
        );
        let icc = resolve_avif_color(Some(p3), Some(source.clone()), None)
            .unwrap()
            .icc;
        assert_eq!(icc.as_deref(), Some(&*source));
        // sRGB needs no profile.
        let icc = resolve_avif_color(Some(zencodec::Cicp::SRGB), None, None)
            .unwrap()
            .icc;
        assert_eq!(icc, None);
    }
    use imgref::Img;
    use rgb::Rgb;
    use zencodec::ImageFormat;

    #[cfg(feature = "encode")]
    #[test]
    fn encoding_with_metadata() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        let enc = AvifEncoderConfig::new().with_quality(80.0);
        let pixels = vec![
            Rgb {
                r: 255u8,
                g: 0,
                b: 0
            };
            16
        ];
        let img = Img::new(pixels, 4, 4);

        let exif = b"fake exif data";
        let output = enc
            .job()
            .with_exif(&exif[..])
            .encoder()
            .unwrap()
            .encode(crate::pixel::from_native_imgref(img.as_ref()))
            .unwrap();
        assert!(!output.data().is_empty());
    }

    #[cfg(feature = "encode")]
    #[test]
    fn four_layer_encode_flow() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200
            };
            8 * 8
        ];
        let img = imgref::ImgVec::new(pixels, 8, 8);

        let config = AvifEncoderConfig::new().with_quality(80.0);
        let output = config
            .job()
            .encoder()
            .unwrap()
            .encode(crate::pixel::from_native_imgref(img.as_ref()))
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Avif);
    }

    #[cfg(feature = "encode")]
    #[test]
    fn try_set_policy_admits_supported_and_rejects_strict() {
        use zencodec::UnsupportedOperation;
        use zencodec::encode::{EncodeJob as _, EncodePolicy, EncoderConfig as _};

        let mut job = AvifEncoderConfig::new().job();
        assert_eq!(job.try_set_policy(EncodePolicy::none()), Ok(()));
        assert_eq!(
            job.try_set_policy(
                EncodePolicy::strip_all().with_color(zencodec::ColorEmitPolicy::Compact)
            ),
            Ok(())
        );
        let retained = job.policy;
        assert_eq!(
            job.try_set_policy(EncodePolicy::none().with_strict(true)),
            Err(UnsupportedOperation::EncodePolicy)
        );
        assert_eq!(job.policy, retained, "rejected policy must not mutate job");
    }
}
