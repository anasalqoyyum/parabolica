//! ReplayGain mode resolution, album-wide peak protection, smooth live gain ramps and optional
//! true-peak protection.

pub mod limiter;

use parabolica_domain::format::PcmSample;
use parabolica_domain::gain::{
    AppliedGain, Decibels, EffectiveGainMode, GainMeasurement, GainSourceStatus, LinearPeak,
    PeakProtection, PeakProvenance, PlaybackContext, ReplayGainMode, ReplayGainSettings,
    ResolvedReplayGain,
};

use limiter::TruePeakLimiter;

/// Duration of a smooth linear gain ramp on an explicit live ReplayGain setting change.
const LIVE_RAMP_SECONDS: f64 = 0.01;

/// Raw source analysis supplied for one track from the user's selected [`AnalysisSource`].
#[derive(Debug, Clone, PartialEq)]
pub enum GainSourceInput {
    /// Analysis is present in the selected source. Album and track measurements stay distinct;
    /// album mode never substitutes `track`.
    Available {
        track: Option<GainMeasurement>,
        album: Option<GainMeasurement>,
        /// Measured peak retained when loudness is unavailable (for example silence or sub-400 ms
        /// audio) so positive preamp can still be peak-bounded.
        track_peak_only: Option<LinearPeak>,
        album_peak_only: Option<LinearPeak>,
        peak_provenance: PeakProvenance,
    },
    NotScanned,
    Stale {
        reason: String,
    },
    Unavailable {
        reason: String,
        track_peak: Option<LinearPeak>,
        album_peak: Option<LinearPeak>,
        peak_provenance: Option<PeakProvenance>,
    },
}

/// Resolve the ReplayGain state and applied gain for one item given `settings`, `context`, and
/// the item's source measurements.
///
/// Peak protection is conservatively independent of listening volume. In album mode it uses the
/// album-wide peak so every track in the album receives the same gain and protection bound,
/// preserving inter-track loudness differences.
pub fn resolve(
    settings: ReplayGainSettings,
    context: PlaybackContext,
    input: GainSourceInput,
) -> ResolvedReplayGain {
    let effective_mode = settings.mode.resolve(context);
    if effective_mode == EffectiveGainMode::Off {
        return ResolvedReplayGain::bypassed(context, settings);
    }

    let ceiling = f64::from(settings.ceiling_dbfs.get());
    let protection = settings.peak_protection;
    let protected = protection != PeakProtection::Off;
    let true_peak_limiter = protection == PeakProtection::TruePeak;

    let (status, base_gain_db, preamp, peak, peak_provenance) = match input {
        GainSourceInput::NotScanned => (
            GainSourceStatus::NotScanned,
            0.0_f64,
            settings.preamp_without_rg,
            None,
            None,
        ),
        GainSourceInput::Stale { reason } => (
            GainSourceStatus::Stale { reason },
            0.0_f64,
            settings.preamp_without_rg,
            None,
            None,
        ),
        GainSourceInput::Unavailable {
            reason,
            track_peak,
            album_peak,
            peak_provenance,
        } => {
            let peak = match effective_mode {
                EffectiveGainMode::Track => track_peak,
                EffectiveGainMode::Album => album_peak,
                EffectiveGainMode::Off => None,
            };
            (
                GainSourceStatus::Unavailable { reason },
                0.0_f64,
                settings.preamp_without_rg,
                peak,
                peak.and(peak_provenance),
            )
        }
        GainSourceInput::Available {
            track,
            album,
            track_peak_only,
            album_peak_only,
            peak_provenance,
        } => {
            let (selected, peak_only) = match effective_mode {
                EffectiveGainMode::Track => (track, track_peak_only),
                EffectiveGainMode::Album => (album, album_peak_only),
                EffectiveGainMode::Off => unreachable!(),
            };
            match selected {
                Some(measurement) => (
                    GainSourceStatus::Measured {
                        measurement,
                        peak_provenance,
                    },
                    f64::from(measurement.gain.get()),
                    settings.preamp_with_rg,
                    measurement.peak,
                    measurement.peak.map(|_| peak_provenance),
                ),
                None => match peak_only {
                    Some(peak) => (
                        GainSourceStatus::Unavailable {
                            reason: "No gated loudness".into(),
                        },
                        0.0_f64,
                        settings.preamp_without_rg,
                        Some(peak),
                        Some(peak_provenance),
                    ),
                    None => (
                        GainSourceStatus::NotScanned,
                        0.0_f64,
                        settings.preamp_without_rg,
                        None,
                        None,
                    ),
                },
            }
        }
    };

    let requested_db = base_gain_db + f64::from(preamp.get());
    // With protection Off the ceiling control is inactive, so clipping means exceeding full scale.
    let bound_ceiling = if protected { ceiling } else { 0.0 };
    let (applied_db, peak_missing, clipping_risk) =
        apply_peak_bound(requested_db, peak, bound_ceiling, protected);

    let requested = Decibels::new(requested_db as f32).unwrap_or(Decibels::ZERO);
    let applied = Decibels::new(applied_db as f32).unwrap_or(Decibels::ZERO);

    ResolvedReplayGain {
        configured_mode: settings.mode,
        effective_mode,
        context,
        source: settings.source,
        status,
        preamp,
        protection,
        ceiling_dbfs: settings.ceiling_dbfs,
        gain: AppliedGain { requested, applied },
        peak,
        peak_provenance,
        peak_missing,
        clipping_risk,
        true_peak_limiter,
    }
}

/// Compute `(applied_db, peak_missing, clipping_risk)` for `requested_db` and optional `peak`.
/// Clipping risk is reported only when protection is off and the gain exceeds the bound.
fn apply_peak_bound(
    requested_db: f64,
    peak: Option<LinearPeak>,
    ceiling_dbfs: f64,
    protected: bool,
) -> (f64, bool, bool) {
    if !requested_db.is_finite() {
        return (0.0, false, false);
    }
    match peak {
        Some(linear_peak) => {
            let p = f64::from(linear_peak.get());
            if !p.is_finite() || p < 0.0 {
                // Treat invalid peaks defensively as absent.
                let safe_cap = ceiling_dbfs.min(0.0);
                if protected {
                    (requested_db.min(safe_cap), true, false)
                } else {
                    (requested_db, true, requested_db > safe_cap)
                }
            } else if p == 0.0 {
                // Silence has zero amplitude; any finite gain stays at zero.
                (requested_db, false, false)
            } else {
                let bound_db = ceiling_dbfs - 20.0 * p.log10();
                if protected {
                    (requested_db.min(bound_db), false, false)
                } else {
                    (requested_db, false, requested_db > bound_db)
                }
            }
        }
        None => {
            // Absent peak: 0 dB or attenuation never boosts into an unknown peak; positive boost
            // cannot be verified against clipping, so protection caps it conservatively.
            let unverified = requested_db > 0.0;
            if protected && unverified {
                (ceiling_dbfs.min(0.0), true, false)
            } else {
                (requested_db, unverified, unverified)
            }
        }
    }
}

/// Stateful per-stream ReplayGain processor running in `f64` PCM before resampling.
///
/// Track boundaries jump directly to the next track's gain without fades. Explicit live setting
/// changes ramp smoothly over 10 ms to avoid clicks. When gain is unity and the true-peak limiter
/// is inactive, samples pass through untouched.
#[derive(Debug)]
pub struct GainProcessor {
    channels: usize,
    sample_rate: u32,
    current_linear: f64,
    target_linear: f64,
    ramp_step: f64,
    limiter: Option<TruePeakLimiter>,
    /// Chronologically buffered frames drained when a live change disables the true-peak limiter.
    pending_out: Vec<PcmSample>,
}

impl GainProcessor {
    pub fn new(channels: usize, sample_rate: u32, resolved: Option<&ResolvedReplayGain>) -> Self {
        let linear = resolved.map_or(1.0, ResolvedReplayGain::linear_gain);
        let limiter = resolved
            .filter(|rg| rg.true_peak_limiter)
            .map(|rg| TruePeakLimiter::new(channels, sample_rate, rg.ceiling_linear()));
        Self {
            channels: channels.max(1),
            sample_rate: sample_rate.max(1),
            current_linear: linear,
            target_linear: linear,
            ramp_step: 0.0,
            limiter,
            pending_out: Vec::new(),
        }
    }

    /// Switch directly to the next track's resolved gain at a gapless track boundary (no fade).
    pub fn set_track_gain(&mut self, resolved: Option<&ResolvedReplayGain>) {
        let linear = resolved.map_or(1.0, ResolvedReplayGain::linear_gain);
        self.current_linear = linear;
        self.target_linear = linear;
        self.ramp_step = 0.0;
        self.configure_limiter(resolved);
    }

    /// Smoothly ramp to a new gain after an explicit live ReplayGain setting change.
    pub fn ramp_to(&mut self, resolved: Option<&ResolvedReplayGain>) {
        let linear = resolved.map_or(1.0, ResolvedReplayGain::linear_gain);
        self.target_linear = linear;
        let delta = (self.target_linear - self.current_linear).abs();
        let ramp_frames = (f64::from(self.sample_rate) * LIVE_RAMP_SECONDS).max(1.0);
        self.ramp_step = delta / ramp_frames;
        self.configure_limiter(resolved);
    }

    /// Reconfigure for a new source sample rate or channel layout after flushing any prior tail.
    pub fn reconfigure(
        &mut self,
        channels: usize,
        sample_rate: u32,
        resolved: Option<&ResolvedReplayGain>,
    ) {
        self.channels = channels.max(1);
        self.sample_rate = sample_rate.max(1);
        let linear = resolved.map_or(1.0, ResolvedReplayGain::linear_gain);
        self.current_linear = linear;
        self.target_linear = linear;
        self.ramp_step = 0.0;
        self.limiter = resolved
            .filter(|rg| rg.true_peak_limiter)
            .map(|rg| TruePeakLimiter::new(self.channels, self.sample_rate, rg.ceiling_linear()));
        self.pending_out.clear();
    }

    fn configure_limiter(&mut self, resolved: Option<&ResolvedReplayGain>) {
        match resolved.filter(|rg| rg.true_peak_limiter) {
            Some(rg) => {
                let ceiling = rg.ceiling_linear();
                match &mut self.limiter {
                    Some(limiter) if limiter.channels() == self.channels => {
                        limiter.set_ceiling(ceiling);
                    }
                    _ => {
                        if let Some(mut old) = self.limiter.take() {
                            old.flush(&mut self.pending_out);
                        }
                        self.limiter = Some(TruePeakLimiter::new(
                            self.channels,
                            self.sample_rate,
                            ceiling,
                        ));
                    }
                }
            }
            None => {
                if let Some(mut old) = self.limiter.take() {
                    old.flush(&mut self.pending_out);
                }
            }
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.current_linear == 1.0
            && self.target_linear == 1.0
            && self.limiter.is_none()
            && self.pending_out.is_empty()
    }

    /// Process interleaved `f64` PCM frames, writing output frames into `out`.
    pub fn process(&mut self, input: &[PcmSample], out: &mut Vec<PcmSample>) {
        if !self.pending_out.is_empty() {
            out.append(&mut self.pending_out);
        }
        if self.is_passthrough() {
            out.extend_from_slice(input);
            return;
        }
        let mut scaled = Vec::new();
        let target_buf: &mut Vec<PcmSample> = if self.limiter.is_some() {
            scaled.reserve(input.len());
            &mut scaled
        } else {
            &mut *out
        };

        if self.current_linear == self.target_linear {
            let g = self.current_linear;
            if g == 1.0 {
                target_buf.extend_from_slice(input);
            } else {
                target_buf.extend(input.iter().map(|&s| s * g));
            }
        } else {
            let step = self.ramp_step.max(1e-12);
            for frame in input.chunks_exact(self.channels) {
                if self.current_linear < self.target_linear {
                    self.current_linear = (self.current_linear + step).min(self.target_linear);
                } else if self.current_linear > self.target_linear {
                    self.current_linear = (self.current_linear - step).max(self.target_linear);
                }
                let g = self.current_linear;
                for &sample in frame {
                    target_buf.push(sample * g);
                }
            }
        }

        if let Some(limiter) = &mut self.limiter {
            limiter.process(&scaled, out);
        }
    }

    /// Flush any buffered lookahead frames (only non-empty when the true-peak limiter is active or
    /// draining after a live disable).
    pub fn flush(&mut self, out: &mut Vec<PcmSample>) {
        if !self.pending_out.is_empty() {
            out.append(&mut self.pending_out);
        }
        if let Some(limiter) = &mut self.limiter {
            limiter.flush(out);
        }
    }
}

/// Format a human-readable summary of a resolved ReplayGain state for player/inspector labels.
pub fn summary_label(resolved: &ResolvedReplayGain) -> String {
    if resolved.effective_mode == EffectiveGainMode::Off {
        return "ReplayGain off".into();
    }
    let mode = match (resolved.configured_mode, resolved.effective_mode) {
        (ReplayGainMode::Auto, EffectiveGainMode::Album) => "Auto (Album)",
        (ReplayGainMode::Auto, EffectiveGainMode::Track) => "Auto (Track)",
        (_, EffectiveGainMode::Album) => "Album",
        (_, EffectiveGainMode::Track) => "Track",
        (_, EffectiveGainMode::Off) => "Off",
    };
    match &resolved.status {
        GainSourceStatus::Bypassed => "ReplayGain off".into(),
        GainSourceStatus::NotScanned => format!("RG {mode} · Not scanned"),
        GainSourceStatus::Stale { .. } => format!("RG {mode} · Stale"),
        GainSourceStatus::Unavailable { .. } => format!("RG {mode} · Unavailable"),
        GainSourceStatus::Measured { .. } => {
            let applied = resolved.gain.applied.get();
            if resolved.gain.limited_by_protection() {
                format!(
                    "RG {mode} {applied:+.2} dB (requested {:+.2} dB, protected)",
                    resolved.gain.requested.get()
                )
            } else if resolved.clipping_risk {
                format!("RG {mode} {applied:+.2} dB (clipping risk)")
            } else {
                format!("RG {mode} {applied:+.2} dB")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parabolica_domain::gain::{AnalysisSource, PeakMethod};

    fn measurement(gain: f32, peak: Option<f32>, peak_method: PeakMethod) -> GainMeasurement {
        GainMeasurement {
            gain: Decibels::new(gain).unwrap(),
            peak: peak.map(|p| LinearPeak::new(p).unwrap()),
            peak_method,
        }
    }

    #[test]
    fn album_mode_uses_one_album_bound_preserving_inter_track_differences() {
        let settings = ReplayGainSettings {
            mode: ReplayGainMode::Album,
            source: AnalysisSource::AppLibrary,
            preamp_with_rg: Decibels::new(4.0).unwrap(),
            preamp_without_rg: Decibels::ZERO,
            peak_protection: PeakProtection::PreventClipping,
            ceiling_dbfs: Decibels::ZERO,
        };
        let album = measurement(2.0, Some(0.8), PeakMethod::Sample);
        let quiet_track = GainSourceInput::Available {
            track: Some(measurement(10.0, Some(0.2), PeakMethod::Sample)),
            album: Some(album),
            track_peak_only: None,
            album_peak_only: None,
            peak_provenance: PeakProvenance::Sample,
        };
        let loud_track = GainSourceInput::Available {
            track: Some(measurement(-4.0, Some(0.8), PeakMethod::Sample)),
            album: Some(album),
            track_peak_only: None,
            album_peak_only: None,
            peak_provenance: PeakProvenance::Sample,
        };

        let q = resolve(settings, PlaybackContext::OrderedAlbum, quiet_track);
        let l = resolve(settings, PlaybackContext::OrderedAlbum, loud_track);

        // Requested = +2.0 + 4.0 = +6.0 dB; album peak 0.8 gives bound = -20*log10(0.8) ~= +1.9382 dB.
        assert_eq!(q.gain, l.gain);
        assert!(q.gain.limited_by_protection());
        assert!((q.gain.requested.get() - 6.0).abs() < 1e-4);
        assert!((q.gain.applied.get() - 1.9382).abs() < 1e-3);
        assert!((0.8 * q.linear_gain() - 1.0).abs() < 1e-5);
        assert!(!q.clipping_risk);
    }

    #[test]
    fn auto_mode_switches_between_album_and_track_without_substituting_missing_album() {
        let settings = ReplayGainSettings {
            mode: ReplayGainMode::Auto,
            ..ReplayGainSettings::default()
        };
        let track_only = GainSourceInput::Available {
            track: Some(measurement(-6.0, Some(0.5), PeakMethod::Sample)),
            album: None,
            track_peak_only: None,
            album_peak_only: None,
            peak_provenance: PeakProvenance::Sample,
        };

        let mixed = resolve(settings, PlaybackContext::Mixed, track_only.clone());
        assert_eq!(mixed.effective_mode, EffectiveGainMode::Track);
        assert!((mixed.gain.applied.get() + 6.0).abs() < 1e-4);

        let ordered = resolve(settings, PlaybackContext::OrderedAlbum, track_only);
        assert_eq!(ordered.effective_mode, EffectiveGainMode::Album);
        assert_eq!(ordered.status, GainSourceStatus::NotScanned);
        assert_eq!(ordered.gain.applied, Decibels::ZERO);
    }

    #[test]
    fn handles_silence_missing_peak_stale_and_unprotected_clipping_risk() {
        let protected = ReplayGainSettings {
            mode: ReplayGainMode::Track,
            preamp_with_rg: Decibels::new(3.0).unwrap(),
            peak_protection: PeakProtection::PreventClipping,
            ceiling_dbfs: Decibels::new(-1.0).unwrap(),
            ..ReplayGainSettings::default()
        };
        // Silence (peak == 0.0) allows full requested gain without clipping.
        let silent = resolve(
            protected,
            PlaybackContext::Mixed,
            GainSourceInput::Available {
                track: Some(measurement(6.0, Some(0.0), PeakMethod::Sample)),
                album: None,
                track_peak_only: None,
                album_peak_only: None,
                peak_provenance: PeakProvenance::Sample,
            },
        );
        assert!((silent.gain.applied.get() - 9.0).abs() < 1e-4);
        assert!(!silent.clipping_risk);

        // Missing peak with positive requested gain caps conservatively at ceiling.
        let missing_peak = resolve(
            protected,
            PlaybackContext::Mixed,
            GainSourceInput::Available {
                track: Some(measurement(2.0, None, PeakMethod::Sample)),
                album: None,
                track_peak_only: None,
                album_peak_only: None,
                peak_provenance: PeakProvenance::FileTag,
            },
        );
        assert!(missing_peak.peak_missing);
        assert!(!missing_peak.clipping_risk);
        assert!(missing_peak.gain.limited_by_protection());
        assert!((missing_peak.gain.applied.get() + 1.0).abs() < 1e-4);

        // Stale analysis does not apply scanned gain.
        let stale = resolve(
            protected,
            PlaybackContext::Mixed,
            GainSourceInput::Stale {
                reason: "File changed".into(),
            },
        );
        assert!(matches!(stale.status, GainSourceStatus::Stale { .. }));
        assert_eq!(stale.gain.applied, Decibels::ZERO);

        // Unprotected mode applies requested gain and flags clipping risk.
        let unprotected = ReplayGainSettings {
            peak_protection: PeakProtection::Off,
            ..protected
        };
        let risky = resolve(
            unprotected,
            PlaybackContext::Mixed,
            GainSourceInput::Available {
                track: Some(measurement(2.0, Some(0.9), PeakMethod::Sample)),
                album: None,
                track_peak_only: None,
                album_peak_only: None,
                peak_provenance: PeakProvenance::Sample,
            },
        );
        assert!((risky.gain.applied.get() - 5.0).abs() < 1e-4);
        assert!(!risky.gain.limited_by_protection());
        assert!(risky.clipping_risk);

        // Without protection the inactive ceiling does not lower the clipping bound: +0.5 dB on a
        // 0.9 peak stays below full scale although it exceeds the configured -1 dBFS ceiling.
        let below_full_scale = resolve(
            ReplayGainSettings {
                preamp_with_rg: Decibels::ZERO,
                ..unprotected
            },
            PlaybackContext::Mixed,
            GainSourceInput::Available {
                track: Some(measurement(0.5, Some(0.9), PeakMethod::Sample)),
                album: None,
                track_peak_only: None,
                album_peak_only: None,
                peak_provenance: PeakProvenance::Sample,
            },
        );
        assert!(!below_full_scale.clipping_risk);
    }

    #[test]
    fn live_gain_change_ramps_smoothly_and_unity_passes_through_bit_identically() {
        let mut proc = GainProcessor::new(2, 1000, None);
        assert!(proc.is_passthrough());
        let input = vec![0.5_f64; 40];
        let mut out = Vec::new();
        proc.process(&input, &mut out);
        assert_eq!(out, input);

        // Explicit live change to -6.0206 dB (linear ~0.5) ramps smoothly over 10 frames at 1 kHz.
        let target = resolve(
            ReplayGainSettings {
                mode: ReplayGainMode::Track,
                ..ReplayGainSettings::default()
            },
            PlaybackContext::Mixed,
            GainSourceInput::Available {
                track: Some(measurement(-6.0206, Some(0.5), PeakMethod::Sample)),
                album: None,
                track_peak_only: None,
                album_peak_only: None,
                peak_provenance: PeakProvenance::Sample,
            },
        );
        proc.ramp_to(Some(&target));
        out.clear();
        proc.process(&vec![1.0_f64; 40], &mut out);
        let left: Vec<f64> = out.iter().step_by(2).copied().collect();
        assert!(left[..10].windows(2).all(|w| w[0] > w[1]), "{left:?}");
        assert!((left[10] - target.linear_gain()).abs() < 1e-5);
        assert!((left[19] - target.linear_gain()).abs() < 1e-5);
    }

    #[test]
    fn disabling_true_peak_limiter_preserves_buffered_frames_and_ramps_live_gain() {
        let with_limiter = resolve(
            ReplayGainSettings {
                mode: ReplayGainMode::Track,
                peak_protection: PeakProtection::TruePeak,
                ceiling_dbfs: Decibels::ZERO,
                ..ReplayGainSettings::default()
            },
            PlaybackContext::Mixed,
            GainSourceInput::Available {
                track: Some(measurement(-6.0206, Some(0.5), PeakMethod::TruePeak)),
                album: None,
                track_peak_only: None,
                album_peak_only: None,
                peak_provenance: PeakProvenance::TruePeak,
            },
        );
        let mut proc = GainProcessor::new(1, 48_000, Some(&with_limiter));
        let first_block: Vec<f64> = (1..=200).map(|i| i as f64 / 1000.0).collect();
        let mut out = Vec::new();
        proc.process(&first_block, &mut out);
        // The lookahead FIFO holds 96 frames at 48 kHz.
        assert_eq!(out.len(), 104);

        // Disable ReplayGain (and its true-peak limiter) mid-stream.
        let off =
            ResolvedReplayGain::bypassed(PlaybackContext::Mixed, ReplayGainSettings::default());
        proc.ramp_to(Some(&off));

        let second_block: Vec<f64> = vec![0.4; 600];
        proc.process(&second_block, &mut out);
        proc.flush(&mut out);

        // Zero frames dropped across the disable transition.
        assert_eq!(out.len(), first_block.len() + second_block.len());
        // The drained frames 104..200 keep the first block's exact chronological order and gain.
        let g_old = with_limiter.linear_gain();
        for (i, &sample) in out[..200].iter().enumerate() {
            let expected = first_block[i] * g_old;
            assert!(
                (sample - expected).abs() < 1e-9,
                "frame {i}: {sample} != {expected}"
            );
        }
        // Right after frame 200, the live gain ramp smoothly rises toward unity (0.4 * 1.0 = 0.4).
        assert!(out[200] < out[250] && out[250] < out[600]);
        assert!((out[799] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn unavailable_gain_uses_mode_specific_peak_for_album_and_track() {
        let settings = ReplayGainSettings {
            mode: ReplayGainMode::Album,
            preamp_without_rg: Decibels::new(6.0).unwrap(),
            peak_protection: PeakProtection::PreventClipping,
            ceiling_dbfs: Decibels::ZERO,
            ..ReplayGainSettings::default()
        };
        let quiet_track = GainSourceInput::Unavailable {
            reason: "Malformed gain tag".into(),
            track_peak: LinearPeak::new(0.25),
            album_peak: LinearPeak::new(1.0),
            peak_provenance: Some(PeakProvenance::FileTag),
        };
        let loud_track = GainSourceInput::Unavailable {
            reason: "Malformed gain tag".into(),
            track_peak: LinearPeak::new(1.0),
            album_peak: LinearPeak::new(1.0),
            peak_provenance: Some(PeakProvenance::FileTag),
        };

        // Album mode uses the shared album peak (1.0), capping both tracks identically at 0 dB.
        let q_album = resolve(settings, PlaybackContext::OrderedAlbum, quiet_track.clone());
        let l_album = resolve(settings, PlaybackContext::OrderedAlbum, loud_track);
        assert_eq!(q_album.gain.applied, Decibels::ZERO);
        assert_eq!(q_album.gain, l_album.gain);
        assert_eq!(q_album.peak, LinearPeak::new(1.0));

        // Track mode uses the track's own peak (0.25), allowing the full +6 dB without-RG preamp.
        let track_settings = ReplayGainSettings {
            mode: ReplayGainMode::Track,
            ..settings
        };
        let q_track = resolve(track_settings, PlaybackContext::Mixed, quiet_track);
        assert!((q_track.gain.applied.get() - 6.0).abs() < 1e-4);
        assert_eq!(q_track.peak, LinearPeak::new(0.25));
    }
}
