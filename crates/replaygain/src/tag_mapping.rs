//! Conversion between measurements and conventional `REPLAYGAIN_*` Vorbis comment values.
//!
//! Formatting matches foobar2000 and the ReplayGain 2.0 specification: signed two-decimal dB text
//! with a ` dB` suffix for gains, and unitless six-decimal linear amplitude for peaks.

use parabolica_domain::gain::{Decibels, GainMeasurement, LinearPeak, PeakMethod, StoredGains};
use parabolica_domain::tags::{FieldChange, FieldEdit, TagField};

pub const TRACK_GAIN_KEY: &str = "REPLAYGAIN_TRACK_GAIN";
pub const TRACK_PEAK_KEY: &str = "REPLAYGAIN_TRACK_PEAK";
pub const ALBUM_GAIN_KEY: &str = "REPLAYGAIN_ALBUM_GAIN";
pub const ALBUM_PEAK_KEY: &str = "REPLAYGAIN_ALBUM_PEAK";

/// Parsed ReplayGain fields from a file's metadata tags.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReplayGainTags {
    pub track_gain: Option<Decibels>,
    pub track_peak: Option<LinearPeak>,
    pub album_gain: Option<Decibels>,
    pub album_peak: Option<LinearPeak>,
    /// Descriptions of malformed tag values encountered while parsing.
    pub invalid: Vec<String>,
}

impl ReplayGainTags {
    pub fn is_empty(&self) -> bool {
        self.track_gain.is_none()
            && self.track_peak.is_none()
            && self.album_gain.is_none()
            && self.album_peak.is_none()
    }

    pub fn to_stored_gains(&self) -> StoredGains {
        StoredGains {
            track: self.track_gain.map(|gain| GainMeasurement {
                gain,
                peak: self.track_peak,
                peak_method: PeakMethod::Sample,
            }),
            album: self.album_gain.map(|gain| GainMeasurement {
                gain,
                peak: self.album_peak,
                peak_method: PeakMethod::Sample,
            }),
        }
    }
}

/// Format a gain in dB as conventional signed two-decimal text (`-11.06 dB`, `+2.79 dB`).
pub fn format_gain_db(db: f64) -> Option<String> {
    if !db.is_finite() {
        return None;
    }
    // Avoid emitting `-0.00 dB` for tiny negative values that round to zero.
    let normalized = if db.abs() < 0.005 { 0.0 } else { db };
    Some(format!("{normalized:+.2} dB"))
}

/// Format a unitless linear peak amplitude to six decimals (`0.399994`). Never formatted in dB.
pub fn format_peak(peak: f64) -> Option<String> {
    if !peak.is_finite() || peak < 0.0 {
        return None;
    }
    Some(format!("{peak:.6}"))
}

/// Parse a conventional ReplayGain gain value such as `-11.06 dB`, `+2.79dB`, or `-3.5`.
pub fn parse_gain_db(text: &str) -> Option<Decibels> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let number = if bytes.len() >= 2 && bytes[bytes.len() - 2..].eq_ignore_ascii_case(b"db") {
        trimmed[..bytes.len() - 2].trim_end()
    } else {
        trimmed
    };
    if number.is_empty() {
        return None;
    }
    let value: f64 = number.parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    Decibels::new(value as f32)
}

/// Parse a unitless linear peak amplitude such as `0.399994`. Rejects negative, non-finite, or
/// dB-suffixed text.
pub fn parse_peak(text: &str) -> Option<LinearPeak> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: f64 = trimmed.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    LinearPeak::new(value as f32)
}

/// Parse `REPLAYGAIN_*` comments from `(key, value)` pairs.
///
/// Keys are matched ignoring ASCII case. If a key appears more than once, the first valid value
/// is kept and malformed entries are recorded in [`ReplayGainTags::invalid`].
pub fn parse_vorbis_comments<'a>(
    comments: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> ReplayGainTags {
    let mut tags = ReplayGainTags::default();
    for (key, value) in comments {
        if key.eq_ignore_ascii_case(TRACK_GAIN_KEY) {
            if tags.track_gain.is_none() {
                match parse_gain_db(value) {
                    Some(gain) => tags.track_gain = Some(gain),
                    None => tags
                        .invalid
                        .push(format!("{TRACK_GAIN_KEY} has invalid value {value:?}")),
                }
            }
        } else if key.eq_ignore_ascii_case(TRACK_PEAK_KEY) {
            if tags.track_peak.is_none() {
                match parse_peak(value) {
                    Some(peak) => tags.track_peak = Some(peak),
                    None => tags
                        .invalid
                        .push(format!("{TRACK_PEAK_KEY} has invalid value {value:?}")),
                }
            }
        } else if key.eq_ignore_ascii_case(ALBUM_GAIN_KEY) {
            if tags.album_gain.is_none() {
                match parse_gain_db(value) {
                    Some(gain) => tags.album_gain = Some(gain),
                    None => tags
                        .invalid
                        .push(format!("{ALBUM_GAIN_KEY} has invalid value {value:?}")),
                }
            }
        } else if key.eq_ignore_ascii_case(ALBUM_PEAK_KEY) && tags.album_peak.is_none() {
            match parse_peak(value) {
                Some(peak) => tags.album_peak = Some(peak),
                None => tags
                    .invalid
                    .push(format!("{ALBUM_PEAK_KEY} has invalid value {value:?}")),
            }
        }
    }
    tags
}

/// Build safe tag edits for a track-only scan. Album tags already in the file are left untouched.
pub fn track_field_changes(track_gain_db: Option<f64>, track_peak: f64) -> Vec<FieldChange> {
    let mut changes = Vec::with_capacity(2);
    changes.push(gain_change(TagField::ReplayGainTrackGain, track_gain_db));
    if let Some(peak) = format_peak(track_peak) {
        changes.push(FieldChange {
            field: TagField::ReplayGainTrackPeak,
            edit: FieldEdit::Replace(vec![peak]),
        });
    }
    changes
}

/// Build safe tag edits for an album scan, updating both track and album ReplayGain fields.
pub fn album_field_changes(
    track_gain_db: Option<f64>,
    track_peak: f64,
    album_gain_db: Option<f64>,
    album_peak: f64,
) -> Vec<FieldChange> {
    let mut changes = track_field_changes(track_gain_db, track_peak);
    changes.push(gain_change(TagField::ReplayGainAlbumGain, album_gain_db));
    if let Some(peak) = format_peak(album_peak) {
        changes.push(FieldChange {
            field: TagField::ReplayGainAlbumPeak,
            edit: FieldEdit::Replace(vec![peak]),
        });
    }
    changes
}

fn gain_change(field: TagField, gain_db: Option<f64>) -> FieldChange {
    match gain_db.and_then(format_gain_db) {
        Some(formatted) => FieldChange {
            field,
            edit: FieldEdit::Replace(vec![formatted]),
        },
        None => FieldChange {
            field,
            edit: FieldEdit::Remove,
        },
    }
}

/// Whether two tag sets differ at standard tag precision (0.01 dB for gain, 1e-6 for peak).
pub fn tags_differ(a: &ReplayGainTags, b: &ReplayGainTags) -> bool {
    let gain_eq = |x: Option<Decibels>, y: Option<Decibels>| match (x, y) {
        (None, None) => true,
        (Some(x), Some(y)) => (x.get() - y.get()).abs() < 0.015,
        _ => false,
    };
    let peak_eq = |x: Option<LinearPeak>, y: Option<LinearPeak>| match (x, y) {
        (None, None) => true,
        (Some(x), Some(y)) => (x.get() - y.get()).abs() < 1e-5,
        _ => false,
    };
    !gain_eq(a.track_gain, b.track_gain)
        || !peak_eq(a.track_peak, b.track_peak)
        || !gain_eq(a.album_gain, b.album_gain)
        || !peak_eq(a.album_peak, b.album_peak)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_foobar2000_compatible_gains_and_peaks() {
        assert_eq!(format_gain_db(-11.060142).as_deref(), Some("-11.06 dB"));
        assert_eq!(format_gain_db(14.984088).as_deref(), Some("+14.98 dB"));
        assert_eq!(format_gain_db(-0.001).as_deref(), Some("+0.00 dB"));
        assert_eq!(format_gain_db(0.0).as_deref(), Some("+0.00 dB"));
        assert_eq!(format_gain_db(f64::NAN), None);
        assert_eq!(format_gain_db(f64::INFINITY), None);

        assert_eq!(format_peak(0.399993896484).as_deref(), Some("0.399994"));
        assert_eq!(format_peak(0.0).as_deref(), Some("0.000000"));
        assert_eq!(format_peak(1.0).as_deref(), Some("1.000000"));
        assert_eq!(format_peak(-0.01), None);
        assert_eq!(format_peak(f64::NAN), None);
    }

    #[test]
    fn parses_valid_and_rejects_malformed_replaygain_values() {
        assert_eq!(parse_gain_db("-11.06 dB"), Decibels::new(-11.06));
        assert_eq!(parse_gain_db("+14.98DB"), Decibels::new(14.98));
        assert_eq!(parse_gain_db("  -7.95  "), Decibels::new(-7.95));
        assert_eq!(parse_gain_db("0 dB"), Decibels::new(0.0));
        for bad in ["", "dB", "NaN dB", "inf dB", "-7.5 LUFS", "abc"] {
            assert_eq!(parse_gain_db(bad), None, "expected {bad:?} to fail");
        }

        assert_eq!(parse_peak("0.399994"), LinearPeak::new(0.399994));
        assert_eq!(parse_peak(" 0.000000 "), LinearPeak::new(0.0));
        assert_eq!(parse_peak("1.045123"), LinearPeak::new(1.045123));
        for bad in ["", "-0.1", "0.5 dB", "NaN", "inf", "peak"] {
            assert_eq!(parse_peak(bad), None, "expected {bad:?} to fail");
        }
    }

    #[test]
    fn vorbis_comments_round_trip_and_flag_invalid_entries() {
        let parsed = parse_vorbis_comments([
            ("TITLE", "Track 1"),
            ("replaygain_track_gain", "-11.06 dB"),
            ("REPLAYGAIN_TRACK_PEAK", "0.399994"),
            ("REPLAYGAIN_ALBUM_GAIN", "-9.90 dB"),
            ("REPLAYGAIN_ALBUM_PEAK", "bad"),
        ]);
        assert_eq!(parsed.track_gain, Decibels::new(-11.06));
        assert_eq!(parsed.track_peak, LinearPeak::new(0.399994));
        assert_eq!(parsed.album_gain, Decibels::new(-9.90));
        assert_eq!(parsed.album_peak, None);
        assert_eq!(parsed.invalid.len(), 1);
        assert!(parsed.invalid[0].contains("REPLAYGAIN_ALBUM_PEAK"));

        let stored = parsed.to_stored_gains();
        assert_eq!(stored.track.unwrap().gain, Decibels::new(-11.06).unwrap());
        assert_eq!(stored.album.unwrap().peak, None);
    }

    #[test]
    fn album_and_track_field_changes_match_conventional_keys() {
        let track_only = track_field_changes(None, 0.0);
        assert_eq!(
            track_only,
            vec![
                FieldChange {
                    field: TagField::ReplayGainTrackGain,
                    edit: FieldEdit::Remove,
                },
                FieldChange {
                    field: TagField::ReplayGainTrackPeak,
                    edit: FieldEdit::Replace(vec!["0.000000".into()]),
                },
            ]
        );

        let album = album_field_changes(Some(-11.0601), 0.399994, Some(-9.8957), 0.400235);
        assert_eq!(album.len(), 4);
        assert_eq!(
            album[0],
            FieldChange {
                field: TagField::ReplayGainTrackGain,
                edit: FieldEdit::Replace(vec!["-11.06 dB".into()]),
            }
        );
        assert_eq!(
            album[2],
            FieldChange {
                field: TagField::ReplayGainAlbumGain,
                edit: FieldEdit::Replace(vec!["-9.90 dB".into()]),
            }
        );
        assert_eq!(
            album[3],
            FieldChange {
                field: TagField::ReplayGainAlbumPeak,
                edit: FieldEdit::Replace(vec!["0.400235".into()]),
            }
        );
    }

    #[test]
    fn compares_app_and_file_tags_at_tag_precision() {
        let app = ReplayGainTags {
            track_gain: Decibels::new(-11.060142),
            track_peak: LinearPeak::new(0.3999939),
            album_gain: Decibels::new(-9.895724),
            album_peak: LinearPeak::new(0.4002347),
            invalid: Vec::new(),
        };
        let file_same = ReplayGainTags {
            track_gain: Decibels::new(-11.06),
            track_peak: LinearPeak::new(0.399994),
            album_gain: Decibels::new(-9.90),
            album_peak: LinearPeak::new(0.400235),
            invalid: Vec::new(),
        };
        let file_diff = ReplayGainTags {
            track_gain: Decibels::new(-10.50),
            ..file_same.clone()
        };
        assert!(!tags_differ(&app, &file_same));
        assert!(tags_differ(&app, &file_diff));
    }

    #[test]
    fn parse_gain_db_rejects_multibyte_utf8_without_panicking() {
        for bad in ["−", "−3.0 dB", "-6.5 €", "é", "€db", "dB", "日本語"] {
            assert_eq!(parse_gain_db(bad), None, "expected {bad:?} to be rejected");
        }
    }
}
