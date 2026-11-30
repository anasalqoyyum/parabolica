//! ReplayGain playback context detection, explicit App Library vs File Tags resolution, and
//! off-thread full-content verification with per-file caching.
//!
//! App Library analysis and File Tags remain strictly separate sources. Playback never silently
//! falls back from one source to another, and album mode never substitutes track gain.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    mpsc::{self, Receiver, Sender},
};
use std::thread::{self, JoinHandle};
use std::time::UNIX_EPOCH;

use parabolica_audio::dsp::replaygain::{GainSourceInput, resolve};
use parabolica_audio::transitions::PlaybackSequence;
use parabolica_domain::control::CancelToken;
use parabolica_domain::files::ContentDigest;
use parabolica_domain::gain::{
    AnalysisSource, Decibels, GainMeasurement, LinearPeak, PeakMethod, PeakProvenance,
    PlaybackContext, ReplayGainMode, ReplayGainSettings, ResolvedReplayGain,
};
use parabolica_domain::ids::{JobId, MediaFileId, QueueEntryId, ReleaseId};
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

/// How the queue worker should apply the resolved ReplayGain results.
#[derive(Debug)]
pub(crate) enum ResolveTarget {
    /// Start a newly selected sequence once the active track's gain is verified.
    Start {
        paused: bool,
        sequence: PlaybackSequence,
        selected: QueueEntryId,
    },
    /// Apply an explicit live settings or Auto-context change to the active track and queue.
    LiveUpdate,
    /// Update only pending queue gains and the comparison card without altering the active track.
    PendingOnly,
    /// Refresh only the UI comparison card (for example when ReplayGain is Off or after a track change).
    ComparisonOnly,
}

#[derive(Debug)]
pub(crate) struct ResolveJob {
    pub id: u64,
    pub current: Option<(QueueEntryId, MediaFileId, PathBuf)>,
    pub entries: Vec<(QueueEntryId, ResolvedSource)>,
    pub settings: ReplayGainSettings,
    pub context: PlaybackContext,
    pub target: ResolveTarget,
    pub invalidate_cache: bool,
}

#[derive(Debug)]
pub(crate) enum ResolveResult {
    Immediate {
        id: u64,
        target: ResolveTarget,
        gains: HashMap<QueueEntryId, ResolvedReplayGain>,
        comparison: Option<SourceComparison>,
    },
    Pending {
        id: u64,
        gains: HashMap<QueueEntryId, ResolvedReplayGain>,
    },
    Comparison {
        id: u64,
        comparison: Option<SourceComparison>,
    },
}

enum ResolverMessage {
    Run {
        job: Box<ResolveJob>,
        cancel: CancelToken,
    },
    Shutdown,
}

/// Dedicated background thread for ReplayGain file fingerprinting and tag reads so full-content
/// verification never blocks the queue command worker.
pub(crate) struct ReplayGainResolver {
    requests: Sender<ResolverMessage>,
    results: Receiver<ResolveResult>,
    active_cancel: Arc<Mutex<CancelToken>>,
    thread: Option<JoinHandle<()>>,
}

impl ReplayGainResolver {
    pub(crate) fn start(storage: Option<Storage>) -> Self {
        let (req_tx, req_rx) = mpsc::channel();
        let (res_tx, res_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("parabolica-rg-resolver".into())
            .spawn(move || resolver_loop(storage, req_rx, res_tx))
            .expect("replaygain resolver thread starts");
        Self {
            requests: req_tx,
            results: res_rx,
            active_cancel: Arc::new(Mutex::new(CancelToken::new())),
            thread: Some(thread),
        }
    }

    /// Cancel any in-flight verification and submit a new background job.
    pub(crate) fn submit(&self, job: ResolveJob) {
        let next = CancelToken::new();
        {
            let mut active = self.active_cancel.lock().unwrap_or_else(|e| e.into_inner());
            active.cancel();
            *active = next.clone();
        }
        let _ = self.requests.send(ResolverMessage::Run {
            job: Box::new(job),
            cancel: next,
        });
    }

    pub(crate) fn cancel(&self) {
        self.active_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel();
    }

    pub(crate) fn try_recv(&self) -> Option<ResolveResult> {
        self.results.try_recv().ok()
    }
}

impl Drop for ReplayGainResolver {
    fn drop(&mut self) {
        self.cancel();
        let _ = self.requests.send(ResolverMessage::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStat {
    path: PathBuf,
    size_bytes: u64,
    modified_unix_nanos: i128,
}

#[derive(Debug, Clone)]
struct CachedAppVerification {
    stat: FileStat,
    scan: JobId,
    expected_digest: Option<ContentDigest>,
    input: GainSourceInput,
    summary: AppSourceSummary,
}

#[derive(Debug, Clone)]
struct CachedTagVerification {
    stat: FileStat,
    summary: FileTagSummary,
}

#[derive(Default)]
struct VerificationCache {
    app: HashMap<MediaFileId, CachedAppVerification>,
    tags: HashMap<MediaFileId, CachedTagVerification>,
    invalidations: u64,
}

impl VerificationCache {
    fn clear(&mut self) {
        self.app.clear();
        self.tags.clear();
    }

    fn invalidate_group(&mut self, storage: &Storage, file: MediaFileId, scan: JobId) {
        let _ = storage.invalidate_replaygain_for_file(file);
        self.app.retain(|_, cached| cached.scan != scan);
        self.invalidations = self.invalidations.wrapping_add(1);
    }

    fn load_app(
        &mut self,
        storage: Option<&Storage>,
        file: MediaFileId,
        path: &Path,
        cancel: &CancelToken,
    ) -> Result<(GainSourceInput, AppSourceSummary), Cancelled> {
        let Some(storage) = storage else {
            return Ok((GainSourceInput::NotScanned, AppSourceSummary::NotScanned));
        };
        let published = match storage.published_analysis(file) {
            Ok(Some(published)) => published,
            Ok(None) => return Ok((GainSourceInput::NotScanned, AppSourceSummary::NotScanned)),
            Err(error) => {
                let reason = format!("Can't read saved analysis: {error}");
                return Ok((
                    GainSourceInput::Unavailable {
                        reason,
                        track_peak: None,
                        album_peak: None,
                        peak_provenance: None,
                    },
                    AppSourceSummary::NotScanned,
                ));
            }
        };
        if published.stale {
            return Ok((
                GainSourceInput::Stale {
                    reason: "Saved scan is stale; review and rescan in ReplayGain".into(),
                },
                AppSourceSummary::Stale {
                    reason: "Scan is stale".into(),
                },
            ));
        }

        let stat = match read_file_stat(path) {
            Ok(stat) => stat,
            Err(error) => {
                if error.kind() == io::ErrorKind::NotFound {
                    self.invalidate_group(storage, file, published.scan);
                }
                return Ok((
                    GainSourceInput::Stale {
                        reason: format!("File could not be verified: {error}"),
                    },
                    AppSourceSummary::Stale {
                        reason: "File unavailable".into(),
                    },
                ));
            }
        };

        if let Some(cached) = self.app.get(&file)
            && cached.stat == stat
            && cached.scan == published.scan
            && cached.expected_digest == published.track.signature.content_digest
        {
            return Ok((cached.input.clone(), cached.summary.clone()));
        }

        if cancel.is_cancelled() {
            return Err(Cancelled);
        }

        let current = match parabolica_replaygain::analyze::fingerprint(path, || {
            if cancel.is_cancelled() {
                Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
            } else {
                Ok(())
            }
        }) {
            Ok(signature) => signature,
            Err(error) if cancel.is_cancelled() || error.kind() == io::ErrorKind::Interrupted => {
                return Err(Cancelled);
            }
            Err(error) => {
                if error.kind() == io::ErrorKind::NotFound {
                    self.invalidate_group(storage, file, published.scan);
                }
                return Ok((
                    GainSourceInput::Stale {
                        reason: format!("File could not be verified: {error}"),
                    },
                    AppSourceSummary::Stale {
                        reason: "File unavailable".into(),
                    },
                ));
            }
        };

        if current.size_bytes != published.track.signature.size_bytes
            || current.modified_unix_nanos != published.track.signature.modified_unix_nanos
            || current.content_digest != published.track.signature.content_digest
        {
            self.invalidate_group(storage, file, published.scan);
            return Ok((
                GainSourceInput::Stale {
                    reason: "File changed since scan; rescan in ReplayGain".into(),
                },
                AppSourceSummary::Stale {
                    reason: "File changed since scan".into(),
                },
            ));
        }

        let method = published.track.analysis.peak_method;
        let peak_provenance = PeakProvenance::from(method);
        let track_peak = LinearPeak::new(published.track.analysis.peak as f32);
        let track_gain = published
            .track
            .analysis
            .gain_db()
            .and_then(|db| Decibels::new(db as f32));
        let track = track_gain.map(|gain| GainMeasurement {
            gain,
            peak: track_peak,
            peak_method: method,
        });
        let album_peak = published
            .album_peak
            .and_then(|peak| LinearPeak::new(peak as f32));
        let album_gain = published
            .album_gain_db
            .and_then(|db| Decibels::new(db as f32));
        let album = album_gain.map(|gain| GainMeasurement {
            gain,
            peak: album_peak,
            peak_method: method,
        });
        let input = GainSourceInput::Available {
            track,
            album,
            track_peak_only: track.is_none().then_some(track_peak).flatten(),
            album_peak_only: album.is_none().then_some(album_peak).flatten(),
            peak_provenance,
        };
        let summary = AppSourceSummary::Valid {
            peak_method: method,
            tags: ReplayGainTags {
                track_gain,
                track_peak,
                album_gain,
                album_peak,
                invalid: Vec::new(),
            },
        };

        self.app.insert(
            file,
            CachedAppVerification {
                stat,
                scan: published.scan,
                expected_digest: published.track.signature.content_digest,
                input: input.clone(),
                summary: summary.clone(),
            },
        );
        Ok((input, summary))
    }

    fn load_tags(&mut self, file: MediaFileId, path: &Path) -> FileTagSummary {
        let Ok(stat) = read_file_stat(path) else {
            return read_file_tag_summary(path);
        };
        if let Some(cached) = self.tags.get(&file)
            && cached.stat == stat
        {
            return cached.summary.clone();
        }
        let summary = read_file_tag_summary(path);
        self.tags.insert(
            file,
            CachedTagVerification {
                stat,
                summary: summary.clone(),
            },
        );
        summary
    }

    fn load_source_input(
        &mut self,
        storage: Option<&Storage>,
        file: MediaFileId,
        path: &Path,
        source: AnalysisSource,
        cancel: &CancelToken,
    ) -> Result<GainSourceInput, Cancelled> {
        match source {
            AnalysisSource::AppLibrary => Ok(self.load_app(storage, file, path, cancel)?.0),
            AnalysisSource::FileTags => Ok(file_tag_summary_to_input(self.load_tags(file, path))),
        }
    }

    fn inspect_sources(
        &mut self,
        storage: Option<&Storage>,
        file: MediaFileId,
        path: &Path,
        cancel: &CancelToken,
    ) -> Result<SourceComparison, Cancelled> {
        let (_, app) = self.load_app(storage, file, path, cancel)?;
        if cancel.is_cancelled() {
            return Err(Cancelled);
        }
        let file_tags = self.load_tags(file, path);
        let differs = match (&app, &file_tags) {
            (
                AppSourceSummary::Valid { tags: app_tags, .. },
                FileTagSummary::Present { tags: file_t }
                | FileTagSummary::Invalid { tags: file_t, .. },
            ) => tags_differ(app_tags, file_t),
            _ => false,
        };
        Ok(SourceComparison {
            file,
            app,
            file_tags,
            differs,
        })
    }
}

struct Cancelled;

fn resolver_loop(
    storage: Option<Storage>,
    requests: Receiver<ResolverMessage>,
    results: Sender<ResolveResult>,
) {
    let mut cache = VerificationCache::default();
    while let Ok(message) = requests.recv() {
        let mut latest = match message {
            ResolverMessage::Shutdown => return,
            ResolverMessage::Run { job, cancel } => (job, cancel),
        };
        // Coalesce queued runs, preserving any cache invalidation flag across skipped jobs.
        let mut invalidate = latest.0.invalidate_cache;
        while let Ok(next) = requests.try_recv() {
            match next {
                ResolverMessage::Shutdown => return,
                ResolverMessage::Run { job, cancel } => {
                    invalidate |= job.invalidate_cache;
                    latest = (job, cancel);
                }
            }
        }
        let (job, cancel) = latest;
        if invalidate {
            cache.clear();
        }
        if cancel.is_cancelled() {
            continue;
        }
        run_job(storage.as_ref(), &mut cache, *job, &cancel, &results);
    }
}

fn run_job(
    storage: Option<&Storage>,
    cache: &mut VerificationCache,
    job: ResolveJob,
    cancel: &CancelToken,
    results: &Sender<ResolveResult>,
) {
    if matches!(job.target, ResolveTarget::ComparisonOnly) {
        let comparison = match &job.current {
            Some((_, file, path)) => match cache.inspect_sources(storage, *file, path, cancel) {
                Ok(c) => Some(c),
                Err(Cancelled) => return,
            },
            None => None,
        };
        if !cancel.is_cancelled() {
            let _ = results.send(ResolveResult::Comparison {
                id: job.id,
                comparison,
            });
        }
        return;
    }

    let current_entry = job.current.as_ref().map(|(id, _, _)| *id);
    let current_index = current_entry
        .and_then(|cur| job.entries.iter().position(|(id, _)| *id == cur))
        .unwrap_or(0);

    let mut immediate_gains = HashMap::new();
    let mut resolved_indices: Vec<usize> = Vec::with_capacity(job.entries.len());
    let mut resolved_map: HashMap<QueueEntryId, ResolvedReplayGain> = HashMap::new();
    let mut remaining_indices = Vec::with_capacity(job.entries.len());

    if !job.entries.is_empty() {
        let (entry_id, source) = &job.entries[current_index];
        let resolved = match resolve_one(storage, cache, source, job.settings, job.context, cancel)
        {
            Ok(gain) => gain,
            Err(Cancelled) => return,
        };
        immediate_gains.insert(*entry_id, resolved.clone());
        resolved_map.insert(*entry_id, resolved);
        resolved_indices.push(current_index);

        let mut start_offset = 1;
        if job.settings.mode != ReplayGainMode::Off && job.entries.len() > 1 {
            let next_index = (current_index + 1) % job.entries.len();
            let (next_id, next_source) = &job.entries[next_index];
            let before = cache.invalidations;
            let next_resolved = match resolve_one(
                storage,
                cache,
                next_source,
                job.settings,
                job.context,
                cancel,
            ) {
                Ok(gain) => gain,
                Err(Cancelled) => return,
            };
            immediate_gains.insert(*next_id, next_resolved.clone());
            resolved_map.insert(*next_id, next_resolved);
            resolved_indices.push(next_index);
            if cache.invalidations != before {
                // Re-resolve the current entry if the next entry invalidated their shared album group.
                let (cur_id, cur_source) = &job.entries[current_index];
                let refreshed = match resolve_one(
                    storage,
                    cache,
                    cur_source,
                    job.settings,
                    job.context,
                    cancel,
                ) {
                    Ok(gain) => gain,
                    Err(Cancelled) => return,
                };
                immediate_gains.insert(*cur_id, refreshed.clone());
                resolved_map.insert(*cur_id, refreshed);
            }
            start_offset = 2;
        }

        for offset in start_offset..job.entries.len() {
            remaining_indices.push((current_index + offset) % job.entries.len());
        }
    }

    let comparison = match &job.current {
        Some((_, file, path)) => match cache.inspect_sources(storage, *file, path, cancel) {
            Ok(c) => Some(c),
            Err(Cancelled) => return,
        },
        None => None,
    };

    if cancel.is_cancelled() {
        return;
    }

    let id = job.id;
    let settings = job.settings;
    let context = job.context;
    if results
        .send(ResolveResult::Immediate {
            id,
            target: job.target,
            gains: immediate_gains,
            comparison,
        })
        .is_err()
    {
        return;
    }

    if settings.mode == ReplayGainMode::Off || remaining_indices.is_empty() {
        return;
    }

    // Prioritize the immediate next entry (gapless prefetch candidate) as its own batch, then
    // verify the rest of the queue incrementally so cancellation and updates stay responsive.
    const BATCH_SIZE: usize = 16;
    let mut batch = HashMap::new();
    for (pos, index) in remaining_indices.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return;
        }
        let (entry_id, source) = &job.entries[index];
        let before = cache.invalidations;
        let resolved = match resolve_one(storage, cache, source, settings, context, cancel) {
            Ok(gain) => gain,
            Err(Cancelled) => return,
        };
        batch.insert(*entry_id, resolved.clone());
        resolved_map.insert(*entry_id, resolved);
        if cache.invalidations != before {
            // Propagate any newly invalidated album group to earlier resolved siblings.
            for &earlier_index in &resolved_indices {
                let (earlier_id, earlier_source) = &job.entries[earlier_index];
                let refreshed =
                    match resolve_one(storage, cache, earlier_source, settings, context, cancel) {
                        Ok(gain) => gain,
                        Err(Cancelled) => return,
                    };
                if resolved_map.get(earlier_id) != Some(&refreshed) {
                    batch.insert(*earlier_id, refreshed.clone());
                    resolved_map.insert(*earlier_id, refreshed);
                }
            }
        }
        resolved_indices.push(index);
        if pos == 0 || batch.len() >= BATCH_SIZE {
            let chunk = std::mem::take(&mut batch);
            if results
                .send(ResolveResult::Pending { id, gains: chunk })
                .is_err()
            {
                return;
            }
        }
    }
    if !batch.is_empty() && !cancel.is_cancelled() {
        let _ = results.send(ResolveResult::Pending { id, gains: batch });
    }
}

fn resolve_one(
    storage: Option<&Storage>,
    cache: &mut VerificationCache,
    source: &ResolvedSource,
    settings: ReplayGainSettings,
    context: PlaybackContext,
    cancel: &CancelToken,
) -> Result<ResolvedReplayGain, Cancelled> {
    if settings.mode == ReplayGainMode::Off {
        return Ok(ResolvedReplayGain::bypassed(context, settings));
    }
    let input = match source {
        ResolvedSource::Local { file, path, .. } => {
            cache.load_source_input(storage, *file, path, settings.source, cancel)?
        }
        _ => GainSourceInput::NotScanned,
    };
    Ok(resolve(settings, context, input))
}

fn read_file_stat(path: &Path) -> io::Result<FileStat> {
    let meta = fs::metadata(path)?;
    let modified_unix_nanos = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos() as i128);
    Ok(FileStat {
        path: path.to_path_buf(),
        size_bytes: meta.len(),
        modified_unix_nanos,
    })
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

fn file_tag_summary_to_input(summary: FileTagSummary) -> GainSourceInput {
    match summary {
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
                    track_peak: tags.track_peak,
                    album_peak: tags.album_peak,
                    peak_provenance: Some(PeakProvenance::FileTag),
                }
            }
        }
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
