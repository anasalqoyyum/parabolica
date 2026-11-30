//! ReplayGain values, modes and app volume.

pub mod analysis;

/// A finite gain in decibels.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Decibels(f32);

impl Decibels {
    pub const ZERO: Self = Self(0.0);

    pub fn new(db: f32) -> Option<Self> {
        db.is_finite().then_some(Self(db))
    }

    pub fn get(self) -> f32 {
        self.0
    }
}

/// A unitless linear peak amplitude (1.0 is full scale). Never stored in dB.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct LinearPeak(f32);

impl LinearPeak {
    pub fn new(peak: f32) -> Option<Self> {
        (peak.is_finite() && peak >= 0.0).then_some(Self(peak))
    }

    pub fn get(self) -> f32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeakMethod {
    Sample,
    TruePeak,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GainMeasurement {
    pub gain: Decibels,
    pub peak: Option<LinearPeak>,
    pub peak_method: PeakMethod,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StoredGains {
    pub track: Option<GainMeasurement>,
    pub album: Option<GainMeasurement>,
}

/// The user's ReplayGain choice. Off until peak protection exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplayGainMode {
    #[default]
    Off,
    Track,
    Album,
    Auto,
}

/// How the current queue is being played, used to resolve [`ReplayGainMode::Auto`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackContext {
    /// Tracks of one release in release order.
    OrderedAlbum,
    /// Shuffled, mixed-release or otherwise non-album playback.
    Mixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveGainMode {
    Off,
    Track,
    Album,
}

impl ReplayGainMode {
    pub fn resolve(self, context: PlaybackContext) -> EffectiveGainMode {
        match (self, context) {
            (ReplayGainMode::Off, _) => EffectiveGainMode::Off,
            (ReplayGainMode::Track, _) | (ReplayGainMode::Auto, PlaybackContext::Mixed) => {
                EffectiveGainMode::Track
            }
            (ReplayGainMode::Album, _) | (ReplayGainMode::Auto, PlaybackContext::OrderedAlbum) => {
                EffectiveGainMode::Album
            }
        }
    }
}

/// The measurement the effective mode selects for one item.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GainSelection {
    Bypassed,
    Measured {
        mode: EffectiveGainMode,
        measurement: GainMeasurement,
    },
    /// The mode's measurement is missing. Plays at 0 dB and shows Not scanned; album mode never
    /// substitutes track gain.
    NotScanned {
        mode: EffectiveGainMode,
    },
}

impl GainSelection {
    pub fn select(mode: EffectiveGainMode, gains: &StoredGains) -> Self {
        let measurement = match mode {
            EffectiveGainMode::Off => return GainSelection::Bypassed,
            EffectiveGainMode::Track => gains.track,
            EffectiveGainMode::Album => gains.album,
        };
        match measurement {
            Some(measurement) => GainSelection::Measured { mode, measurement },
            None => GainSelection::NotScanned { mode },
        }
    }
}

/// Gain the engine applies, with the requested value kept for display when protection lowers it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppliedGain {
    pub requested: Decibels,
    pub applied: Decibels,
}

impl AppliedGain {
    pub const UNITY: Self = Self {
        requested: Decibels::ZERO,
        applied: Decibels::ZERO,
    };

    pub fn limited_by_protection(&self) -> bool {
        self.applied.get() < self.requested.get()
    }
}

/// Which analysis source ReplayGain playback reads. Playback never silently falls back between
/// sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnalysisSource {
    #[default]
    AppLibrary,
    FileTags,
}

/// Peak protection applied alongside ReplayGain playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PeakProtection {
    /// No peak attenuation; positive gain that exceeds the ceiling reports a clipping risk.
    Off,
    /// Attenuate requested gain so the measured peak (album peak in album mode) stays at or below
    /// the configured ceiling.
    #[default]
    PreventClipping,
    /// Peak-aware attenuation plus a 4x oversampled true-peak ceiling safeguard.
    TruePeak,
}

/// How the peak value used for playback protection was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeakProvenance {
    Sample,
    TruePeak,
    /// Conventional `REPLAYGAIN_*_PEAK` file tag, which does not record sample vs true peak.
    FileTag,
}

impl From<PeakMethod> for PeakProvenance {
    fn from(method: PeakMethod) -> Self {
        match method {
            PeakMethod::Sample => Self::Sample,
            PeakMethod::TruePeak => Self::TruePeak,
        }
    }
}

/// Persisted ReplayGain playback settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReplayGainSettings {
    pub mode: ReplayGainMode,
    pub source: AnalysisSource,
    pub preamp_with_rg: Decibels,
    pub preamp_without_rg: Decibels,
    pub peak_protection: PeakProtection,
    pub ceiling_dbfs: Decibels,
}

impl ReplayGainSettings {
    pub const PREAMP_MIN_DB: f32 = -15.0;
    pub const PREAMP_MAX_DB: f32 = 15.0;
    pub const CEILING_MIN_DB: f32 = -6.0;
    pub const CEILING_MAX_DB: f32 = 0.0;

    pub fn clamp_preamp(db: f32) -> Decibels {
        let clamped = if db.is_finite() {
            db.clamp(Self::PREAMP_MIN_DB, Self::PREAMP_MAX_DB)
        } else {
            0.0
        };
        Decibels(clamped)
    }

    pub fn clamp_ceiling(db: f32) -> Decibels {
        let clamped = if db.is_finite() {
            db.clamp(Self::CEILING_MIN_DB, Self::CEILING_MAX_DB)
        } else {
            0.0
        };
        Decibels(clamped)
    }
}

impl Default for ReplayGainSettings {
    fn default() -> Self {
        Self {
            mode: ReplayGainMode::Off,
            source: AnalysisSource::AppLibrary,
            preamp_with_rg: Decibels::ZERO,
            preamp_without_rg: Decibels::ZERO,
            peak_protection: PeakProtection::PreventClipping,
            ceiling_dbfs: Decibels::ZERO,
        }
    }
}

/// Resolution outcome for one item's ReplayGain source data.
#[derive(Debug, Clone, PartialEq)]
pub enum GainSourceStatus {
    Bypassed,
    Measured {
        measurement: GainMeasurement,
        peak_provenance: PeakProvenance,
    },
    /// No analysis exists in the selected source for the effective mode.
    NotScanned,
    /// The selected source's analysis is stale (file changed, album regrouped, or old analyzer).
    Stale {
        reason: String,
    },
    /// The item was measured or tagged, but has no usable gain (for example silence or malformed
    /// tags).
    Unavailable {
        reason: String,
    },
}

/// Complete ReplayGain state resolved for one playable entry, carried in engine snapshots for UI
/// and signal-path reporting.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedReplayGain {
    pub configured_mode: ReplayGainMode,
    pub effective_mode: EffectiveGainMode,
    pub context: PlaybackContext,
    pub source: AnalysisSource,
    pub status: GainSourceStatus,
    pub preamp: Decibels,
    pub protection: PeakProtection,
    pub ceiling_dbfs: Decibels,
    pub gain: AppliedGain,
    pub peak: Option<LinearPeak>,
    pub peak_provenance: Option<PeakProvenance>,
    pub peak_missing: bool,
    pub clipping_risk: bool,
    pub true_peak_limiter: bool,
}

impl ResolvedReplayGain {
    pub fn bypassed(context: PlaybackContext, settings: ReplayGainSettings) -> Self {
        Self {
            configured_mode: settings.mode,
            effective_mode: EffectiveGainMode::Off,
            context,
            source: settings.source,
            status: GainSourceStatus::Bypassed,
            preamp: Decibels::ZERO,
            protection: settings.peak_protection,
            ceiling_dbfs: settings.ceiling_dbfs,
            gain: AppliedGain::UNITY,
            peak: None,
            peak_provenance: None,
            peak_missing: false,
            clipping_risk: false,
            true_peak_limiter: false,
        }
    }

    pub fn linear_gain(&self) -> f64 {
        let db = f64::from(self.gain.applied.get());
        if db == 0.0 {
            1.0
        } else {
            10_f64.powf(db / 20.0)
        }
    }

    pub fn ceiling_linear(&self) -> f64 {
        let db = f64::from(self.ceiling_dbfs.get());
        if db == 0.0 {
            1.0
        } else {
            10_f64.powf(db / 20.0)
        }
    }

    pub fn to_gain_selection(&self) -> GainSelection {
        match &self.status {
            GainSourceStatus::Bypassed => GainSelection::Bypassed,
            GainSourceStatus::Measured { measurement, .. } => GainSelection::Measured {
                mode: self.effective_mode,
                measurement: *measurement,
            },
            GainSourceStatus::NotScanned
            | GainSourceStatus::Stale { .. }
            | GainSourceStatus::Unavailable { .. } => GainSelection::NotScanned {
                mode: self.effective_mode,
            },
        }
    }
}

/// App volume as linear amplitude in `[0, 1]`. Separate from Windows and hardware volume.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Volume(f32);

impl Volume {
    pub const UNITY: Self = Self(1.0);

    pub fn new(linear: f32) -> Option<Self> {
        (0.0..=1.0).contains(&linear).then_some(Self(linear))
    }

    pub fn get(self) -> f32 {
        self.0
    }
}
