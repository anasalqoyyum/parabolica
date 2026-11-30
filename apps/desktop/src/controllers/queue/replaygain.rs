//! ReplayGain playback context detection and explicit App Library vs File Tags resolution.
//!
//! App Library analysis and File Tags remain strictly separate sources. Playback never silently
//! falls back from one source to another, and album mode never substitutes track gain.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use parabolica_audio::dsp::replaygain::{GainSourceInput, resolve};
use parabolica_domain::gain::{
    AnalysisSource, Decibels, GainMeasurement, LinearPeak, PeakMethod, PeakProvenance,
    PlaybackContext, ReplayGainMode, ReplayGainSettings, ResolvedReplayGain,
};
use parabolica_domain::ids::{MediaFileId, QueueEntryId, ReleaseId};
use parabolica_domain::queue::QueueSession;
use parabolica_domain::source::{PlayableSource, ResolvedSource};
use parabolica_replaygain::tag_mapping::{ReplayGainTags, parse_vorbis_comments, tags_differ};
use parabolica_storage::Storage;

/// Side-by-side summary of App Library analysis vs File Tags for the currently selected file so
/// the UI can display both sources explicitly and flag when they differ.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceComparison {
    pub file: MediaFileId,
    pub app: AppSourceSummary,
    pub file_tags: FileTagSummary,
    pub differs: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AppSourceSummary {
    NotScanned,
    Stale {
        reason: String,
    },
    Valid {
        peak_method: PeakMethod,
        tags: ReplayGainTags,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileTagSummary {
    Unsupported,
    None,
    Present {
        tags: ReplayGainTags,
    },
    Invalid {
        reason: String,
        tags: ReplayGainTags,
    },
}

/// Determine whether the active queue represents ordered album playback or a shuffled/mixed queue.
pub(crate) fn playback_context(storage: Option<&Storage>, queue: &QueueSession) -> PlaybackContext {
    if queue.shuffle().is_some() {
        return PlaybackContext::Mixed;
    }
    let Some(storage) = storage else {
        return PlaybackContext::Mixed;
    };
    let order = queue.effective_order();
    if order.is_empty() {
        return PlaybackContext::Mixed;
    }
    let by_id: HashMap<QueueEntryId, &PlayableSource> = queue
        .entries()
        .iter()
        .map(|entry| (entry.id, &entry.source))
        .collect();

    let mut album: Option<ReleaseId> = None;
    let mut album_track_count = 0usize;
    let mut prev_order: Option<(u32, u32)> = None;
    let mut seen_files = HashSet::with_capacity(order.len());

    for entry_id in &order {
        let Some(PlayableSource::LocalFile(file_id)) = by_id.get(entry_id) else {
            return PlaybackContext::Mixed;
        };
        if !seen_files.insert(*file_id) {
            return PlaybackContext::Mixed;
        }
        let Ok(Some((release, disc, track, count))) = storage.file_album_order(*file_id) else {
            return PlaybackContext::Mixed;
        };
        match album {
            None => {
                album = Some(release);
                album_track_count = count;
            }
            Some(expected) if expected != release => return PlaybackContext::Mixed,
            Some(_) => {}
        }
        if let Some(prev) = prev_order
            && (disc, track) < prev
        {
            return PlaybackContext::Mixed;
        }
        prev_order = Some((disc, track));
    }

    if order.len() >= 2 || album_track_count == 1 {
        PlaybackContext::OrderedAlbum
    } else {
        PlaybackContext::Mixed
    }
}

/// Resolve ReplayGain for every entry in `entries` using the user's selected source and context.
pub(crate) fn resolve_sequence_gains(
    storage: Option<&Storage>,
    entries: &[(QueueEntryId, ResolvedSource)],
    settings: ReplayGainSettings,
    context: PlaybackContext,
) -> HashMap<QueueEntryId, ResolvedReplayGain> {
    let mut cache: HashMap<MediaFileId, GainSourceInput> = HashMap::new();
    let mut resolved = HashMap::with_capacity(entries.len());

    for (entry_id, source) in entries {
        if settings.mode == ReplayGainMode::Off {
            resolved.insert(*entry_id, ResolvedReplayGain::bypassed(context, settings));
            continue;
        }
        let input = match source {
            ResolvedSource::Local { file, path, .. } => cache
                .entry(*file)
                .or_insert_with(|| load_source_input(storage, *file, path, settings.source))
                .clone(),
            _ => GainSourceInput::NotScanned,
        };
        resolved.insert(*entry_id, resolve(settings, context, input));
    }
    resolved
}

/// Inspect both App Library and File Tags for one file so the UI can show them side by side.
pub(crate) fn inspect_sources(
    storage: Option<&Storage>,
    file: MediaFileId,
    path: &Path,
) -> SourceComparison {
    let app = read_app_summary(storage, file, path);
    let file_tags = read_file_tag_summary(path);
    let differs = match (&app, &file_tags) {
        (
            AppSourceSummary::Valid { tags: app_tags, .. },
            FileTagSummary::Present { tags: file_t } | FileTagSummary::Invalid { tags: file_t, .. },
        ) => tags_differ(app_tags, file_t),
        _ => false,
    };
    SourceComparison {
        file,
        app,
        file_tags,
        differs,
    }
}

fn load_source_input(
    storage: Option<&Storage>,
    file: MediaFileId,
    path: &Path,
    source: AnalysisSource,
) -> GainSourceInput {
    match source {
        AnalysisSource::AppLibrary => load_app_library_input(storage, file, path),
        AnalysisSource::FileTags => load_file_tags_input(path),
    }
}

fn load_app_library_input(
    storage: Option<&Storage>,
    file: MediaFileId,
    path: &Path,
) -> GainSourceInput {
    let Some(storage) = storage else {
        return GainSourceInput::NotScanned;
    };
    let published = match storage.published_analysis(file) {
        Ok(Some(published)) => published,
        Ok(None) => return GainSourceInput::NotScanned,
        Err(error) => {
            return GainSourceInput::Unavailable {
                reason: format!("Can't read saved analysis: {error}"),
                peak: None,
            };
        }
    };
    if published.stale {
        return GainSourceInput::Stale {
            reason: "Saved scan is stale; review and rescan in ReplayGain".into(),
        };
    }
    // Verify current file content using the scanner's full-file SHA-256 fingerprint method.
    let current = match parabolica_replaygain::analyze::fingerprint(path, || Ok(())) {
        Ok(signature) => signature,
        Err(error) => {
            return GainSourceInput::Stale {
                reason: format!("File could not be verified: {error}"),
            };
        }
    };
    if current.size_bytes != published.track.signature.size_bytes
        || current.modified_unix_nanos != published.track.signature.modified_unix_nanos
        || current.content_digest != published.track.signature.content_digest
    {
        return GainSourceInput::Stale {
            reason: "File changed since scan; rescan in ReplayGain".into(),
        };
    }

    let method = published.track.analysis.peak_method;
    let peak_provenance = PeakProvenance::from(method);
    let track_peak = LinearPeak::new(published.track.analysis.peak as f32);
    let track = published
        .track
        .analysis
        .gain_db()
        .and_then(|db| Decibels::new(db as f32))
        .map(|gain| GainMeasurement {
            gain,
            peak: track_peak,
            peak_method: method,
        });
    let album_peak = published
        .album_peak
        .and_then(|peak| LinearPeak::new(peak as f32));
    let album = published
        .album_gain_db
        .and_then(|db| Decibels::new(db as f32))
        .map(|gain| GainMeasurement {
            gain,
            peak: album_peak,
            peak_method: method,
        });

    GainSourceInput::Available {
        track,
        album,
        track_peak_only: track.is_none().then_some(track_peak).flatten(),
        album_peak_only: album.is_none().then_some(album_peak).flatten(),
        peak_provenance,
    }
}

fn load_file_tags_input(path: &Path) -> GainSourceInput {
    match read_file_tag_summary(path) {
        FileTagSummary::Unsupported | FileTagSummary::None => GainSourceInput::NotScanned,
        FileTagSummary::Present { tags } => {
            let stored = tags.to_stored_gains();
            GainSourceInput::Available {
                track: stored.track,
                album: stored.album,
                track_peak_only: stored.track.is_none().then_some(tags.track_peak).flatten(),
                album_peak_only: stored.album.is_none().then_some(tags.album_peak).flatten(),
                peak_provenance: PeakProvenance::FileTag,
            }
        }
        FileTagSummary::Invalid { reason, tags } => {
            if tags.track_gain.is_some() || tags.album_gain.is_some() {
                let stored = tags.to_stored_gains();
                GainSourceInput::Available {
                    track: stored.track,
                    album: stored.album,
                    track_peak_only: stored.track.is_none().then_some(tags.track_peak).flatten(),
                    album_peak_only: stored.album.is_none().then_some(tags.album_peak).flatten(),
                    peak_provenance: PeakProvenance::FileTag,
                }
            } else {
                GainSourceInput::Unavailable {
                    reason,
                    peak: tags
                        .track_peak
                        .or(tags.album_peak)
                        .map(|p| (p, PeakProvenance::FileTag)),
                }
            }
        }
    }
}

fn read_app_summary(storage: Option<&Storage>, file: MediaFileId, path: &Path) -> AppSourceSummary {
    let Some(storage) = storage else {
        return AppSourceSummary::NotScanned;
    };
    let published = match storage.published_analysis(file) {
        Ok(Some(published)) => published,
        _ => return AppSourceSummary::NotScanned,
    };
    if published.stale {
        return AppSourceSummary::Stale {
            reason: "Scan is stale".into(),
        };
    }
    let Ok(current) = parabolica_replaygain::analyze::fingerprint(path, || Ok(())) else {
        return AppSourceSummary::Stale {
            reason: "File unavailable".into(),
        };
    };
    if current.size_bytes != published.track.signature.size_bytes
        || current.modified_unix_nanos != published.track.signature.modified_unix_nanos
        || current.content_digest != published.track.signature.content_digest
    {
        return AppSourceSummary::Stale {
            reason: "File changed since scan".into(),
        };
    }
    let tags = ReplayGainTags {
        track_gain: published
            .track
            .analysis
            .gain_db()
            .and_then(|db| Decibels::new(db as f32)),
        track_peak: LinearPeak::new(published.track.analysis.peak as f32),
        album_gain: published
            .album_gain_db
            .and_then(|db| Decibels::new(db as f32)),
        album_peak: published
            .album_peak
            .and_then(|peak| LinearPeak::new(peak as f32)),
        invalid: Vec::new(),
    };
    AppSourceSummary::Valid {
        peak_method: published.track.analysis.peak_method,
        tags,
    }
}

pub(crate) fn read_file_tag_summary(path: &Path) -> FileTagSummary {
    if !parabolica_tags::writable_format(path) {
        return FileTagSummary::Unsupported;
    }
    let Ok(file_tags) = parabolica_tags::write::read_tags(path) else {
        return FileTagSummary::Unsupported;
    };
    let raw = file_tags.comments();
    let parsed = parse_vorbis_comments(raw.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    if !parsed.invalid.is_empty() {
        return FileTagSummary::Invalid {
            reason: parsed.invalid.join("; "),
            tags: parsed,
        };
    }
    if parsed.is_empty() {
        FileTagSummary::None
    } else {
        FileTagSummary::Present { tags: parsed }
    }
}
