//! Resolve clean aperture exactly and crop before animation orientation.
use crate::alloc_util::AllocPref;
use crate::clap::CleanApertureCrop;
use crate::error::Result;
use crate::image::ImageInfo;
use enough::Stop;
use zenpixels::PixelBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AnimationCrop(CleanApertureCrop);

impl AnimationCrop {
    /// Resolve source rationals without rounding. Native APIs retain arbitrary
    /// rational apertures; this pixel-buffer adapter requires an integral crop.
    pub(super) fn resolve(info: &mut ImageInfo) -> Result<Option<Self>> {
        let Some(clap) = info.clean_aperture else {
            return Ok(None);
        };
        let crop = CleanApertureCrop::resolve(info.width, info.height, clap, None)?;
        info.width = crop.width;
        info.height = crop.height;
        Ok(Some(Self(crop)))
    }

    pub(super) fn apply(
        self,
        pixels: PixelBuf,
        alloc_pref: AllocPref,
        stop: &(impl Stop + ?Sized),
    ) -> Result<PixelBuf> {
        self.0.apply(pixels, alloc_pref, stop)
    }
}

#[test]
fn exact_crop_validation_is_transactional() {
    use crate::CleanAperture;
    let aperture = CleanAperture {
        width_n: 98,
        width_d: 2,
        height_n: 106,
        height_d: 2,
        horiz_off_n: -20,
        horiz_off_d: 4,
        vert_off_n: -8,
        vert_off_d: 4,
    };
    let mut info = ImageInfo {
        width: 65,
        height: 67,
        clean_aperture: Some(aperture),
        ..ImageInfo::default()
    };
    assert_eq!(
        AnimationCrop::resolve(&mut info).unwrap(),
        Some(AnimationCrop(CleanApertureCrop {
            x: 3,
            y: 5,
            width: 49,
            height: 53
        }))
    );
    for bad in [
        CleanAperture {
            width_d: 0,
            ..aperture
        },
        CleanAperture {
            width_n: 97,
            ..aperture
        },
        CleanAperture {
            width_n: 0,
            ..aperture
        },
        CleanAperture {
            horiz_off_n: i32::MAX,
            ..aperture
        },
        CleanAperture {
            horiz_off_n: i32::MIN,
            ..aperture
        },
        CleanAperture {
            horiz_off_n: -19,
            ..aperture
        },
    ] {
        let mut info = ImageInfo {
            width: 65,
            height: 67,
            clean_aperture: Some(bad),
            ..ImageInfo::default()
        };
        assert!(AnimationCrop::resolve(&mut info).is_err());
        assert_eq!((info.width, info.height), (65, 67));
    }
}
