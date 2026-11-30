//! Explicit reviewed FLAC ReplayGain tag writes using the safe backup-and-replace pipeline.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use parabolica_domain::control::CancelToken;
use parabolica_domain::files::{ContentDigest, FileSignature};
use parabolica_domain::gain::{Decibels, LinearPeak, PeakMethod};
use parabolica_domain::ids::{JobId, MediaFileId};
use parabolica_domain::tags::{FieldChange, FieldEdit};
use parabolica_replaygain::tag_mapping::{
    ReplayGainTags, album_field_changes, parse_vorbis_comments, track_field_changes,
};
use parabolica_storage::Storage;
use parabolica_storage::replaygain::{ScanMode, ScanState};
use parabolica_tags::FileTags;
use parabolica_tags::write::{self, FileEdit, NoHooks, Preparation, WriteError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagWriteTargetStatus {
    Ready,
    Unchanged,
    Skipped(String),
}

#[derive(Debug, Clone)]
pub struct TagWriteTarget {
    pub file: MediaFileId,
    pub title: String,
    pub path: Option<PathBuf>,
    pub current: Option<ReplayGainTags>,
    pub proposed: ReplayGainTags,
    pub changes: Vec<FieldChange>,
    pub reviewed: Option<FileSignature>,
    pub old_full_digest: Option<ContentDigest>,
    pub status: TagWriteTargetStatus,
}

#[derive(Debug, Clone)]
pub struct TagWritePreview {
    pub scan: JobId,
    pub peak_method: PeakMethod,
    pub include_album: bool,
    pub targets: Vec<TagWriteTarget>,
}

impl TagWritePreview {
    pub fn writable_count(&self) -> usize {
        self.targets
            .iter()
            .filter(|t| t.status == TagWriteTargetStatus::Ready)
            .count()
    }

    pub fn unchanged_count(&self) -> usize {
        self.targets
            .iter()
            .filter(|t| t.status == TagWriteTargetStatus::Unchanged)
            .count()
    }

    pub fn skipped_count(&self) -> usize {
        self.targets
            .iter()
            .filter(|t| matches!(t.status, TagWriteTargetStatus::Skipped(_)))
            .count()
    }

    pub fn has_writable(&self) -> bool {
        self.writable_count() > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagWriteOutcomeKind {
    Written,
    Unchanged,
    Deferred(String),
    ChangedSinceReview,
    Skipped(String),
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct TagWriteFileOutcome {
    pub file: MediaFileId,
    pub title: String,
    pub kind: TagWriteOutcomeKind,
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct TagWriteReport {
    pub scan: JobId,
    pub outcomes: Vec<TagWriteFileOutcome>,
    pub retry_targets: Vec<TagWriteTarget>,
}

impl TagWriteReport {
    pub fn written_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| o.kind == TagWriteOutcomeKind::Written)
            .count()
    }

    pub fn deferred_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| matches!(o.kind, TagWriteOutcomeKind::Deferred(_)))
            .count()
    }

    pub fn failed_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| {
                matches!(
                    o.kind,
                    TagWriteOutcomeKind::Failed(_) | TagWriteOutcomeKind::ChangedSinceReview
                )
            })
            .count()
    }

    pub fn has_unfinished(&self) -> bool {
        !self.retry_targets.is_empty()
    }
}

/// Build an explicit per-file preview of FLAC ReplayGain tag changes for a completed Ready scan.
pub(super) fn review(storage: &Storage, scan: JobId) -> Result<TagWritePreview, String> {
    let history = storage.scan_history().map_err(|e| e.to_string())?;
    let record = history
        .into_iter()
        .find(|r| r.id == scan)
        .ok_or_else(|| "Scan no longer exists".to_owned())?;
    if record.state != ScanState::Ready {
        return Err("Only completed Ready scans can be written to FLAC tags".to_owned());
    }

    let include_album = record.mode != ScanMode::Tracks;
    let mut targets = Vec::new();

    for group in &record.groups {
        for member in &group.members {
            let Some(measurement) = &member.measurement else {
                targets.push(skipped(
                    member.file,
                    member.title.clone(),
                    None,
                    "Track has no completed measurement".into(),
                ));
                continue;
            };
            if group.stale {
                targets.push(skipped(
                    member.file,
                    member.title.clone(),
                    None,
                    "Scan result is stale; rescan before writing tags".into(),
                ));
                continue;
            }
            let path = match storage.resolve_local_file(member.file) {
                Ok(path) => path,
                Err(_) => {
                    targets.push(skipped(
                        member.file,
                        member.title.clone(),
                        None,
                        "File is missing or its folder is offline".into(),
                    ));
                    continue;
                }
            };
            if !parabolica_tags::writable_format(&path) {
                let ext = path
                    .extension()
                    .map(|e| e.to_string_lossy().to_uppercase())
                    .unwrap_or_else(|| "Non-FLAC".to_owned());
                targets.push(skipped(
                    member.file,
                    member.title.clone(),
                    Some(path),
                    format!("{ext} tag writes are not supported in this build"),
                ));
                continue;
            }

            let reviewed = match write::fingerprint(&path) {
                Ok(sig) => sig,
                Err(error) => {
                    targets.push(skipped(
                        member.file,
                        member.title.clone(),
                        Some(path),
                        format!("Can't read file: {error}"),
                    ));
                    continue;
                }
            };
            if reviewed.content_digest != measurement.signature.content_digest {
                targets.push(skipped(
                    member.file,
                    member.title.clone(),
                    Some(path),
                    "File changed since scan; rescan before writing tags".into(),
                ));
                continue;
            }

            let file_tags = match write::read_tags(&path) {
                Ok(tags) => tags,
                Err(error) => {
                    targets.push(skipped(
                        member.file,
                        member.title.clone(),
                        Some(path),
                        format!("Can't read FLAC metadata: {error}"),
                    ));
                    continue;
                }
            };
            let current = parse_vorbis_comments(
                file_tags
                    .comments()
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str())),
            );

            let mut proposed = ReplayGainTags {
                track_gain: measurement
                    .gain_db()
                    .and_then(|db| Decibels::new(db as f32)),
                track_peak: LinearPeak::new(measurement.peak as f32),
                album_gain: None,
                album_peak: None,
                invalid: Vec::new(),
            };
            let changes = if include_album {
                if let Some(album_peak) = group.peak {
                    proposed.album_gain = group.gain_db.and_then(|db| Decibels::new(db as f32));
                    proposed.album_peak = LinearPeak::new(album_peak as f32);
                    album_field_changes(
                        measurement.gain_db(),
                        measurement.peak,
                        group.gain_db,
                        album_peak,
                    )
                } else {
                    targets.push(skipped(
                        member.file,
                        member.title.clone(),
                        Some(path),
                        "Album analysis is incomplete".into(),
                    ));
                    continue;
                }
            } else {
                track_field_changes(measurement.gain_db(), measurement.peak)
            };

            let status = if comments_match_changes(&file_tags, &changes) {
                TagWriteTargetStatus::Unchanged
            } else {
                TagWriteTargetStatus::Ready
            };

            targets.push(TagWriteTarget {
                file: member.file,
                title: member.title.clone(),
                path: Some(path),
                current: Some(current),
                proposed,
                changes,
                reviewed: Some(reviewed),
                old_full_digest: measurement.signature.content_digest,
                status,
            });
        }
    }

    Ok(TagWritePreview {
        scan,
        peak_method: record.method,
        include_album,
        targets,
    })
}

/// Write reviewed FLAC ReplayGain tags safely with per-file verification, backups, in-use deferral
/// and App Library signature retargeting.
pub(super) fn execute(
    storage: &Storage,
    targets: &[TagWriteTarget],
    scan: JobId,
    backups_root: &Path,
    in_use: &Mutex<Option<PathBuf>>,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(&str, usize, usize),
) -> TagWriteReport {
    let run_backups = backups_root.join(format!("{scan}-{}", JobId::generate()));
    let mut backups_created = false;
    let total = targets.len();
    let mut outcomes = Vec::with_capacity(total);
    let mut retry_targets = Vec::new();

    for (index, target) in targets.iter().enumerate() {
        on_progress(&target.title, index, total);

        match &target.status {
            TagWriteTargetStatus::Skipped(reason) => {
                outcomes.push(TagWriteFileOutcome {
                    file: target.file,
                    title: target.title.clone(),
                    kind: TagWriteOutcomeKind::Skipped(reason.clone()),
                    backup: None,
                });
                continue;
            }
            TagWriteTargetStatus::Unchanged => {
                outcomes.push(TagWriteFileOutcome {
                    file: target.file,
                    title: target.title.clone(),
                    kind: TagWriteOutcomeKind::Unchanged,
                    backup: None,
                });
                continue;
            }
            TagWriteTargetStatus::Ready => {}
        }

        if cancel.is_cancelled() {
            outcomes.push(TagWriteFileOutcome {
                file: target.file,
                title: target.title.clone(),
                kind: TagWriteOutcomeKind::Deferred("Cancelled before write".into()),
                backup: None,
            });
            retry_targets.push(target.clone());
            continue;
        }

        let (Some(path), Some(reviewed)) = (&target.path, &target.reviewed) else {
            outcomes.push(TagWriteFileOutcome {
                file: target.file,
                title: target.title.clone(),
                kind: TagWriteOutcomeKind::Failed("Missing reviewed file metadata".into()),
                backup: None,
            });
            continue;
        };

        if is_open(in_use, path) {
            outcomes.push(TagWriteFileOutcome {
                file: target.file,
                title: target.title.clone(),
                kind: TagWriteOutcomeKind::Deferred(
                    "File is open in the player; stop playback and retry".into(),
                ),
                backup: None,
            });
            retry_targets.push(target.clone());
            continue;
        }

        if !backups_created {
            if let Err(error) = fs::create_dir_all(&run_backups) {
                outcomes.push(TagWriteFileOutcome {
                    file: target.file,
                    title: target.title.clone(),
                    kind: TagWriteOutcomeKind::Failed(format!(
                        "Can't create backup folder: {error}"
                    )),
                    backup: None,
                });
                retry_targets.push(target.clone());
                continue;
            }
            backups_created = true;
        }

        let Some(parent) = path.parent() else {
            outcomes.push(TagWriteFileOutcome {
                file: target.file,
                title: target.title.clone(),
                kind: TagWriteOutcomeKind::Failed("File has no parent folder".into()),
                backup: None,
            });
            continue;
        };
        let temp = parent.join(format!(".parabolica-rg-{}.tmp", JobId::generate()));
        let backup = run_backups.join(format!("{}.flac", target.file));
        let edit = FileEdit {
            fields: &target.changes,
            pictures: &[],
        };

        match write::prepare(path, reviewed, edit, &temp, &backup, &NoHooks) {
            Ok(Preparation::Unchanged) => {
                outcomes.push(TagWriteFileOutcome {
                    file: target.file,
                    title: target.title.clone(),
                    kind: TagWriteOutcomeKind::Unchanged,
                    backup: None,
                });
            }
            Ok(Preparation::Ready(prepared)) => {
                if is_open(in_use, path) {
                    prepared.abandon();
                    outcomes.push(TagWriteFileOutcome {
                        file: target.file,
                        title: target.title.clone(),
                        kind: TagWriteOutcomeKind::Deferred(
                            "File is open in the player; stop playback and retry".into(),
                        ),
                        backup: None,
                    });
                    retry_targets.push(target.clone());
                    continue;
                }
                let backup_path = prepared.backup().to_owned();
                match prepared.commit(&NoHooks) {
                    Ok(new_signature) => {
                        if let Some(old_digest) = target.old_full_digest {
                            let sampled =
                                parabolica_library::index::sampled_digest(path, &new_signature)
                                    .ok();
                            let _ = storage.retarget_verified_tag_write(
                                target.file,
                                old_digest,
                                new_signature,
                                sampled,
                            );
                        }
                        outcomes.push(TagWriteFileOutcome {
                            file: target.file,
                            title: target.title.clone(),
                            kind: TagWriteOutcomeKind::Written,
                            backup: Some(backup_path),
                        });
                    }
                    Err(WriteError::Changed) => {
                        outcomes.push(TagWriteFileOutcome {
                            file: target.file,
                            title: target.title.clone(),
                            kind: TagWriteOutcomeKind::ChangedSinceReview,
                            backup: None,
                        });
                    }
                    Err(WriteError::InUse(msg)) => {
                        outcomes.push(TagWriteFileOutcome {
                            file: target.file,
                            title: target.title.clone(),
                            kind: TagWriteOutcomeKind::Deferred(msg),
                            backup: None,
                        });
                        retry_targets.push(target.clone());
                    }
                    Err(WriteError::Failed(msg)) => {
                        outcomes.push(TagWriteFileOutcome {
                            file: target.file,
                            title: target.title.clone(),
                            kind: TagWriteOutcomeKind::Failed(msg),
                            backup: None,
                        });
                        retry_targets.push(target.clone());
                    }
                }
            }
            Err(WriteError::Changed) => {
                outcomes.push(TagWriteFileOutcome {
                    file: target.file,
                    title: target.title.clone(),
                    kind: TagWriteOutcomeKind::ChangedSinceReview,
                    backup: None,
                });
            }
            Err(WriteError::InUse(msg)) => {
                outcomes.push(TagWriteFileOutcome {
                    file: target.file,
                    title: target.title.clone(),
                    kind: TagWriteOutcomeKind::Deferred(msg),
                    backup: None,
                });
                retry_targets.push(target.clone());
            }
            Err(WriteError::Failed(msg)) => {
                outcomes.push(TagWriteFileOutcome {
                    file: target.file,
                    title: target.title.clone(),
                    kind: TagWriteOutcomeKind::Failed(msg),
                    backup: None,
                });
                retry_targets.push(target.clone());
            }
        }
    }

    on_progress("", total, total);
    TagWriteReport {
        scan,
        outcomes,
        retry_targets,
    }
}

fn skipped(
    file: MediaFileId,
    title: String,
    path: Option<PathBuf>,
    reason: String,
) -> TagWriteTarget {
    TagWriteTarget {
        file,
        title,
        path,
        current: None,
        proposed: ReplayGainTags::default(),
        changes: Vec::new(),
        reviewed: None,
        old_full_digest: None,
        status: TagWriteTargetStatus::Skipped(reason),
    }
}

fn comments_match_changes(file_tags: &FileTags, changes: &[FieldChange]) -> bool {
    let comments = file_tags.comments();
    changes.iter().all(|change| {
        let Ok(keys) = parabolica_tags::fields::vorbis_keys(&change.field) else {
            return false;
        };
        let existing: Vec<&str> = comments
            .iter()
            .filter(|(k, _)| keys.iter().any(|name| k.eq_ignore_ascii_case(name)))
            .map(|(_, v)| v.as_str())
            .collect();
        match &change.edit {
            FieldEdit::Replace(expected) => {
                existing.len() == expected.len()
                    && existing
                        .iter()
                        .zip(expected.iter())
                        .all(|(a, b)| *a == b.as_str())
            }
            FieldEdit::Remove => existing.is_empty(),
            FieldEdit::FillIfEmpty(expected) => {
                !existing.is_empty()
                    || (existing.len() == expected.len()
                        && existing
                            .iter()
                            .zip(expected.iter())
                            .all(|(a, b)| *a == b.as_str()))
            }
        }
    })
}

fn is_open(in_use: &Mutex<Option<PathBuf>>, path: &Path) -> bool {
    let Some(open) = in_use.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return false;
    };
    open == path
        || fs::canonicalize(&open)
            .is_ok_and(|open| fs::canonicalize(path).is_ok_and(|path| open == path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use parabolica_audio::decode::Decoder;
    use parabolica_replaygain::analyze;
    use std::collections::HashSet;

    fn decode_all(path: &Path) -> Vec<f64> {
        let mut decoder = Decoder::open(path).unwrap();
        let mut out = Vec::new();
        let mut block = Vec::new();
        while decoder.next_block(&mut block).unwrap() > 0 {
            out.extend_from_slice(&block);
            block.clear();
        }
        out
    }

    fn setup_scanned_album() -> (tempfile::TempDir, Storage, JobId, Vec<PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("album");
        fs::create_dir_all(&library).unwrap();
        let mut paths = Vec::new();
        for name in ["loud-44100", "quiet-96000"] {
            let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/replaygain/fixtures")
                .join(format!("{name}.flac"));
            let dest = library.join(format!("{name}.flac"));
            fs::copy(source, &dest).unwrap();
            paths.push(dest);
        }
        let storage = Storage::open(dir.path().join("app.db")).unwrap();
        let root_id = parabolica_library::index::add_folder(&storage, &library).unwrap();
        let root = storage
            .library_roots()
            .unwrap()
            .into_iter()
            .find(|r| r.id == root_id)
            .unwrap();
        parabolica_library::index::scan(&storage, &root, &CancelToken::new(), |_| {}).unwrap();

        let all = storage.scan_candidates().unwrap();
        let selected: HashSet<_> = all.iter().map(|c| c.file).collect();
        let groups =
            super::super::grouping::review(&storage, &all, &selected, ScanMode::Album).unwrap();
        let status = Mutex::new(super::super::service::Status::default());
        let cancel = CancelToken::new();
        let playing = std::sync::atomic::AtomicBool::new(false);
        super::super::service::run_for_test(
            &storage,
            &status,
            &cancel,
            &playing,
            groups,
            ScanMode::Album,
            PeakMethod::Sample,
        )
        .unwrap();
        let scan_id = storage.scan_history().unwrap()[0].id;
        storage.publish_scan(scan_id).unwrap();
        (dir, storage, scan_id, paths)
    }

    #[test]
    fn explicit_flac_tag_write_round_trips_preserves_audio_and_retargets_app_library() {
        let (dir, storage, scan_id, paths) = setup_scanned_album();
        let pcm_before: Vec<Vec<f64>> = paths.iter().map(|p| decode_all(p)).collect();
        let preview = review(&storage, scan_id).unwrap();
        assert_eq!(preview.writable_count(), 2);
        assert!(preview.include_album);

        let in_use = Mutex::new(Some(paths[0].clone()));
        let report = execute(
            &storage,
            &preview.targets,
            scan_id,
            &dir.path().join("backups"),
            &in_use,
            &CancelToken::new(),
            |_, _, _| {},
        );
        assert_eq!(report.written_count(), 1);
        assert_eq!(report.deferred_count(), 1);
        assert!(report.has_unfinished());

        // Stop playback on the deferred file and retry unfinished targets.
        *in_use.lock().unwrap() = None;
        let retry = execute(
            &storage,
            &report.retry_targets,
            scan_id,
            &dir.path().join("backups"),
            &in_use,
            &CancelToken::new(),
            |_, _, _| {},
        );
        assert_eq!(retry.written_count(), 1);
        assert!(!retry.has_unfinished());

        // Decoded PCM is bit-identical and conventional REPLAYGAIN_* Vorbis comments are present.
        for (path, before) in paths.iter().zip(pcm_before.iter()) {
            assert_eq!(decode_all(path), *before);
            let tags = write::read_tags(path).unwrap();
            let parsed = parse_vorbis_comments(
                tags.comments()
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str())),
            );
            assert!(parsed.invalid.is_empty());
            assert!(parsed.track_gain.is_some());
            assert!(parsed.track_peak.is_some());
            assert!(parsed.album_gain.is_some());
            assert!(parsed.album_peak.is_some());
        }

        // App library analysis stayed valid and matches current file fingerprints!
        for candidate in storage.scan_candidates().unwrap() {
            let published = storage.published_analysis(candidate.file).unwrap().unwrap();
            assert!(!published.stale);
            let current = analyze::fingerprint(&candidate.path, || Ok(())).unwrap();
            assert_eq!(current, published.track.signature);
        }

        // Reviewing again reports Unchanged for every file.
        let second = review(&storage, scan_id).unwrap();
        assert_eq!(second.writable_count(), 0);
        assert_eq!(second.unchanged_count(), 2);
    }

    #[test]
    fn external_modification_after_review_refuses_tag_write() {
        let (dir, storage, scan_id, paths) = setup_scanned_album();
        let preview = review(&storage, scan_id).unwrap();
        assert_eq!(preview.writable_count(), 2);

        // Mutate the first file externally after review.
        let mut bytes = fs::read(&paths[0]).unwrap();
        bytes.push(0);
        fs::write(&paths[0], bytes).unwrap();

        let in_use = Mutex::new(None);
        let report = execute(
            &storage,
            &preview.targets,
            scan_id,
            &dir.path().join("backups"),
            &in_use,
            &CancelToken::new(),
            |_, _, _| {},
        );
        assert!(
            report
                .outcomes
                .iter()
                .any(|o| o.kind == TagWriteOutcomeKind::ChangedSinceReview)
        );
        assert_eq!(report.written_count(), 1);
    }
}
