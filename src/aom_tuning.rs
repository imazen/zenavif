//! Optional coding controls for the AOM still encoder.

/// AOM's native rate-distortion tune for the primary AV1 item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
#[non_exhaustive]
pub enum AomTune {
    /// AOM's all-intra defaults.
    #[default]
    Psnr,
    /// Perceptual still-image tuning with adaptive sharpness.
    Iq,
    /// Perceptual tuning for SSIMULACRA2.
    Ssimulacra2,
}

/// Whether AOM can spend time on an extra screen-content trial.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
#[non_exhaustive]
pub enum AomScreenTrial {
    /// Use the ordinary screen detector.
    #[default]
    Off,
    /// Try screen modes when the built-in detector's margin is close.
    Detector,
    /// Nominate an eligible trial using a caller's content analysis.
    Nominated,
}

/// Opt-in controls for AOM stills. Auxiliary alpha uses its own coding settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(feature = "routing-replay", serde(default, deny_unknown_fields))]
pub struct AomStillTuning {
    pub(crate) tune: AomTune,
    pub(crate) palette: bool,
    pub(crate) intrabc: bool,
    pub(crate) screen_trial: AomScreenTrial,
    pub(crate) max_partition: Option<u8>,
    pub(crate) superres: Option<u8>,
}

impl AomStillTuning {
    /// Start with the existing AVIF defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Select the primary item's rate-distortion tune.
    pub fn with_tune(mut self, tune: AomTune) -> Self {
        self.tune = tune;
        self
    }

    /// Enable palette search on eligible screen content.
    pub fn with_palette(mut self, enabled: bool) -> Self {
        self.palette = enabled;
        self
    }

    /// Enable intra-block copy search on eligible screen content.
    pub fn with_intrabc(mut self, enabled: bool) -> Self {
        self.intrabc = enabled;
        self
    }

    /// Enable the extra screen-content trial when a screen tool is enabled.
    pub fn with_screen_trial(mut self, trial: AomScreenTrial) -> Self {
        self.screen_trial = trial;
        self
    }

    pub(crate) fn effective_screen_trial(self) -> AomScreenTrial {
        if self.palette || self.intrabc {
            self.screen_trial
        } else {
            AomScreenTrial::Off
        }
    }

    /// Limit the largest partition to 4, 8, 16, 32, 64 or 128 pixels.
    pub fn with_max_partition(mut self, pixels: Option<u8>) -> Self {
        self.max_partition = pixels;
        self
    }

    /// Code at a reduced width using denominator 9–16, then upscale in AV1.
    /// This requires lossy PSNR tuning and disables loop restoration.
    pub fn with_superres(mut self, denominator: Option<u8>) -> Self {
        self.superres = denominator;
        self
    }
}
