//! Persisted ReplayGain playback settings (`audio.replaygain`).

use parabolica_domain::gain::{AnalysisSource, PeakProtection, ReplayGainMode, ReplayGainSettings};
use parabolica_storage::preferences::Preference;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SavedReplayGain(pub ReplayGainSettings);

impl Preference for SavedReplayGain {
    const KEY: &'static str = "audio.replaygain";

    fn encode(&self) -> String {
        let s = self.0;
        let mode = match s.mode {
            ReplayGainMode::Off => "off",
            ReplayGainMode::Track => "track",
            ReplayGainMode::Album => "album",
            ReplayGainMode::Auto => "auto",
        };
        let source = match s.source {
            AnalysisSource::AppLibrary => "app",
            AnalysisSource::FileTags => "tags",
        };
        let protection = match s.peak_protection {
            PeakProtection::Off => "off",
            PeakProtection::PreventClipping => "peak",
            PeakProtection::TruePeak => "true_peak",
        };
        format!(
            "v1\n{mode}\n{source}\n{:.2}\n{:.2}\n{protection}\n{:.2}",
            s.preamp_with_rg.get(),
            s.preamp_without_rg.get(),
            s.ceiling_dbfs.get(),
        )
    }

    fn decode(stored: &str) -> Option<Self> {
        let mut lines = stored.split('\n');
        if lines.next()? != "v1" {
            return None;
        }
        let mode = match lines.next()? {
            "off" => ReplayGainMode::Off,
            "track" => ReplayGainMode::Track,
            "album" => ReplayGainMode::Album,
            "auto" => ReplayGainMode::Auto,
            _ => return None,
        };
        let source = match lines.next()? {
            "app" => AnalysisSource::AppLibrary,
            "tags" => AnalysisSource::FileTags,
            _ => return None,
        };
        let preamp_with_rg: f32 = lines.next()?.parse().ok()?;
        let preamp_without_rg: f32 = lines.next()?.parse().ok()?;
        if !preamp_with_rg.is_finite()
            || !preamp_without_rg.is_finite()
            || !(ReplayGainSettings::PREAMP_MIN_DB..=ReplayGainSettings::PREAMP_MAX_DB)
                .contains(&preamp_with_rg)
            || !(ReplayGainSettings::PREAMP_MIN_DB..=ReplayGainSettings::PREAMP_MAX_DB)
                .contains(&preamp_without_rg)
        {
            return None;
        }
        let peak_protection = match lines.next()? {
            "off" => PeakProtection::Off,
            "peak" => PeakProtection::PreventClipping,
            "true_peak" => PeakProtection::TruePeak,
            _ => return None,
        };
        let ceiling_dbfs: f32 = lines.next()?.parse().ok()?;
        if !ceiling_dbfs.is_finite()
            || !(ReplayGainSettings::CEILING_MIN_DB..=ReplayGainSettings::CEILING_MAX_DB)
                .contains(&ceiling_dbfs)
        {
            return None;
        }
        if lines.next().is_some() {
            return None;
        }
        Some(Self(ReplayGainSettings {
            mode,
            source,
            preamp_with_rg: ReplayGainSettings::clamp_preamp(preamp_with_rg),
            preamp_without_rg: ReplayGainSettings::clamp_preamp(preamp_without_rg),
            peak_protection,
            ceiling_dbfs: ReplayGainSettings::clamp_ceiling(ceiling_dbfs),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parabolica_domain::gain::Decibels;

    #[test]
    fn settings_round_trip_through_storage_and_reject_corrupt_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rg.db");
        let saved = SavedReplayGain(ReplayGainSettings {
            mode: ReplayGainMode::Auto,
            source: AnalysisSource::FileTags,
            preamp_with_rg: Decibels::new(2.5).unwrap(),
            preamp_without_rg: Decibels::new(-3.0).unwrap(),
            peak_protection: PeakProtection::TruePeak,
            ceiling_dbfs: Decibels::new(-1.0).unwrap(),
        });
        let storage = parabolica_storage::Storage::open(&path).unwrap();
        storage.save_preference(&saved).unwrap();
        drop(storage);
        let reopened = parabolica_storage::Storage::open(&path).unwrap();
        assert_eq!(
            reopened.preference::<SavedReplayGain>().unwrap(),
            Some(saved)
        );

        for invalid in [
            "v2\noff\napp\n0\n0\npeak\n0",
            "v1\nunknown\napp\n0\n0\npeak\n0",
            "v1\nauto\nother\n0\n0\npeak\n0",
            "v1\nauto\napp\n25\n0\npeak\n0",
            "v1\nauto\napp\nNaN\n0\npeak\n0",
            "v1\nauto\napp\n0\n0\npeak\n1.0",
            "v1\nauto\napp\n0\n0\npeak\n0\nextra",
        ] {
            assert!(
                SavedReplayGain::decode(invalid).is_none(),
                "expected {invalid:?} to fail"
            );
        }
    }
}
