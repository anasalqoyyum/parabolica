//! Explicit reviewed FLAC ReplayGain tag writes using the shared restart-safe tag-write job
//! ledger (`Storage::create_tag_write` + `parabolica_tags::job::run`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use parabolica_domain::control::CancelToken;
use parabolica_domain::files::{ContentDigest, FileSignature};
use parabolica_domain::gain::{Decibels, LinearPeak, PeakMethod};
use parabolica_domain::ids::{JobId, MediaFileId, ReleaseId};
use parabolica_domain::tags::{FieldChange, FieldEdit, TagPatch};
use parabolica_replaygain::tag_mapping::{
    ReplayGainTags, album_field_changes, parse_vorbis_comments, track_field_changes,
};
use parabolica_storage::Storage;
use parabolica_storage::replaygain::{ScanMode, ScanState};
use parabolica_storage::tag_writes::{NewTagWrite, TagTargetState, TagWriteTarget as StoredTarget};
use parabolica_tags::FileTags;
use parabolica_tags::job::{self, Ledger, SidecarState, TargetPlan, TargetState};
use parabolica_tags::write::{self, NoHooks};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagWriteTargetStatus {
    Ready,
    Unchanged,
    Skipped(String),
}

#[derive(Debug, Clone)]
pub struct TagWriteTarget {
    pub file: MediaFileId,
    pub group_ordinal: usize,
    pub album: Option<ReleaseId>,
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
    pub previous_jobs: HashMap<ReleaseId, JobId>,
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

    for (group_ordinal, group) in record.groups.iter().enumerate() {
        let mut group_targets = Vec::with_capacity(group.members.len());
        let mut group_stale_reason: Option<String> = None;

        for member in &group.members {
            let album =
                storage
                    .album_of_file(member.file)
                    .ok()
                    .flatten()
                    .or_else(|| {
                        group.reviewed.albums.iter().find_map(|(album, files)| {
                            files.contains(&member.file).then_some(*album)
                        })
                    });
            let Some(measurement) = &member.measurement else {
                if include_album && group_stale_reason.is_none() {
                    group_stale_reason = Some(format!(
                        "Album group is incomplete because {} has no measurement; rescan before writing album tags",
                        member.title
                    ));
                }
                group_targets.push(skipped(
                    member.file,
                    group_ordinal,
                    album,
                    member.title.clone(),
                    None,
                    "Track has no completed measurement".into(),
                ));
                continue;
            };
            if group.stale {
                group_targets.push(skipped(
                    member.file,
                    group_ordinal,
                    album,
                    member.title.clone(),
                    None,
                    "Scan result is stale; rescan before writing tags".into(),
                ));
                continue;
            }
            let path = match storage.resolve_local_file(member.file) {
                Ok(path) => path,
                Err(_) => {
                    if include_album && group_stale_reason.is_none() {
                        group_stale_reason = Some(format!(
                            "Album group is stale because {} is missing or offline; rescan before writing album tags",
                            member.title
                        ));
                    }
                    group_targets.push(skipped(
                        member.file,
                        group_ordinal,
                        album,
                        member.title.clone(),
                        None,
                        "File is missing or its folder is offline".into(),
                    ));
                    continue;
                }
            };
            // Always verify every album contributor's full-file fingerprint (even non-FLAC members)
            // so obsolete album measurements are never written to unchanged siblings.
            let reviewed = match write::fingerprint(&path) {
                Ok(sig) => sig,
                Err(error) => {
                    if include_album && group_stale_reason.is_none() {
                        group_stale_reason = Some(format!(
                            "Album group is stale because {} could not be verified ({error}); rescan before writing album tags",
                            member.title
                        ));
                    }
                    group_targets.push(skipped(
                        member.file,
                        group_ordinal,
                        album,
                        member.title.clone(),
                        Some(path),
                        format!("Can't read file: {error}"),
                    ));
                    continue;
                }
            };
            if reviewed.content_digest != measurement.signature.content_digest {
                if include_album && group_stale_reason.is_none() {
                    group_stale_reason = Some(format!(
                        "Album group is stale because {} changed since scan; rescan before writing album tags",
                        member.title
                    ));
                }
                group_targets.push(skipped(
                    member.file,
                    group_ordinal,
                    album,
                    member.title.clone(),
                    Some(path),
                    "File changed since scan; rescan before writing tags".into(),
                ));
                continue;
            }
            if !parabolica_tags::writable_format(&path) {
                let ext = path
                    .extension()
                    .map(|e| e.to_string_lossy().to_uppercase())
                    .unwrap_or_else(|| "Non-FLAC".to_owned());
                group_targets.push(skipped(
                    member.file,
                    group_ordinal,
                    album,
                    member.title.clone(),
                    Some(path),
                    format!("{ext} tag writes are not supported in this build"),
                ));
                continue;
            }

            let file_tags = match write::read_tags(&path) {
                Ok(tags) => tags,
                Err(error) => {
                    group_targets.push(skipped(
                        member.file,
                        group_ordinal,
                        album,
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
                    group_targets.push(skipped(
                        member.file,
                        group_ordinal,
                        album,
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

            group_targets.push(TagWriteTarget {
                file: member.file,
                group_ordinal,
                album,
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

        if let Some(reason) = group_stale_reason {
            let _ = storage.mark_scan_stale(scan);
            for target in &mut group_targets {
                if !matches!(target.status, TagWriteTargetStatus::Skipped(_)) {
                    target.status = TagWriteTargetStatus::Skipped(reason.clone());
                    target.changes.clear();
                }
            }
        }
        targets.extend(group_targets);
    }

    Ok(TagWritePreview {
        scan,
        peak_method: record.method,
        include_album,
        targets,
    })
}

/// Write reviewed FLAC ReplayGain tags safely through the persisted tag-write job ledger so
/// crash recovery, backups, restore and history match `Files & tags`.
#[allow(clippy::too_many_arguments)]
pub(super) fn execute(
    storage: &Storage,
    targets: &[TagWriteTarget],
    scan: JobId,
    previous_jobs: &HashMap<ReleaseId, JobId>,
    backups_root: &Path,
    in_use: &Mutex<Option<PathBuf>>,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(&str, usize, usize),
) -> TagWriteReport {
    let total = targets.len();
    let mut outcomes_by_file: HashMap<MediaFileId, TagWriteFileOutcome> =
        HashMap::with_capacity(total);
    let mut retry_targets = Vec::new();
    let mut new_jobs = previous_jobs.clone();
    let mut grouped_albums: Vec<(ReleaseId, Vec<&TagWriteTarget>)> = Vec::new();

    for target in targets {
        match &target.status {
            TagWriteTargetStatus::Skipped(reason) => {
                outcomes_by_file.insert(
                    target.file,
                    TagWriteFileOutcome {
                        file: target.file,
                        title: target.title.clone(),
                        kind: TagWriteOutcomeKind::Skipped(reason.clone()),
                        backup: None,
                    },
                );
            }
            TagWriteTargetStatus::Unchanged => {
                outcomes_by_file.insert(
                    target.file,
                    TagWriteFileOutcome {
                        file: target.file,
                        title: target.title.clone(),
                        kind: TagWriteOutcomeKind::Unchanged,
                        backup: None,
                    },
                );
            }
            TagWriteTargetStatus::Ready => {
                let album = target
                    .album
                    .or_else(|| storage.album_of_file(target.file).ok().flatten());
                match (album, &target.path, &target.reviewed) {
                    (Some(album), Some(_), Some(_)) => {
                        if let Some((_, list)) =
                            grouped_albums.iter_mut().find(|(id, _)| *id == album)
                        {
                            list.push(target);
                        } else {
                            grouped_albums.push((album, vec![target]));
                        }
                    }
                    _ => {
                        outcomes_by_file.insert(
                            target.file,
                            TagWriteFileOutcome {
                                file: target.file,
                                title: target.title.clone(),
                                kind: TagWriteOutcomeKind::Failed(
                                    "Missing reviewed file or album metadata".into(),
                                ),
                                backup: None,
                            },
                        );
                    }
                }
            }
        }
    }

    // Before writing any album tags, revalidate every contributor in each affected scan group
    // (including Unchanged, unsupported-format, and cross-release "Scan as one album" members).
    let album_groups: HashSet<usize> = grouped_albums
        .iter()
        .flat_map(|(_, list)| list.iter())
        .filter(|t| {
            t.changes.iter().any(|c| {
                matches!(
                    c.field,
                    parabolica_domain::tags::TagField::ReplayGainAlbumGain
                        | parabolica_domain::tags::TagField::ReplayGainAlbumPeak
                )
            })
        })
        .map(|t| t.group_ordinal)
        .collect();
    let mut stale_groups: HashMap<usize, (Option<MediaFileId>, String)> = HashMap::new();
    if !album_groups.is_empty() {
        let record = storage
            .scan_history()
            .ok()
            .and_then(|history| history.into_iter().find(|r| r.id == scan));
        match record {
            Some(record) if record.state == ScanState::Ready => {
                for &ordinal in &album_groups {
                    let Some(group) = record.groups.get(ordinal) else {
                        stale_groups.insert(
                            ordinal,
                            (
                                None,
                                "Album group no longer exists; rescan before writing album tags"
                                    .into(),
                            ),
                        );
                        continue;
                    };
                    if group.stale {
                        stale_groups.insert(
                            ordinal,
                            (
                                None,
                                "Album group is stale; rescan before writing album tags".into(),
                            ),
                        );
                        continue;
                    }
                    for member in &group.members {
                        let Some(measurement) = &member.measurement else {
                            let _ = storage.invalidate_replaygain_for_file(member.file);
                            stale_groups.insert(
                                ordinal,
                                (
                                    Some(member.file),
                                    format!(
                                        "Album group is incomplete because {} has no measurement; rescan before writing album tags",
                                        member.title
                                    ),
                                ),
                            );
                            break;
                        };
                        let ok = storage
                            .resolve_local_file(member.file)
                            .ok()
                            .and_then(|path| write::fingerprint(&path).ok())
                            .is_some_and(|current| {
                                current.content_digest == measurement.signature.content_digest
                            });
                        if !ok {
                            let _ = storage.invalidate_replaygain_for_file(member.file);
                            stale_groups.insert(
                                ordinal,
                                (
                                    Some(member.file),
                                    format!(
                                        "Album group is stale because {} changed since review; rescan before writing album tags",
                                        member.title
                                    ),
                                ),
                            );
                            break;
                        }
                    }
                }
            }
            _ => {
                for &ordinal in &album_groups {
                    stale_groups.insert(
                        ordinal,
                        (
                            None,
                            "Scan result is stale; rescan before writing album tags".into(),
                        ),
                    );
                }
            }
        }
        // Update any already-recorded Unchanged outcome for a contributor that changed after review.
        for &(changed_file, _) in stale_groups.values() {
            if let Some(changed_file) = changed_file
                && let Some(outcome) = outcomes_by_file.get_mut(&changed_file)
                && outcome.kind == TagWriteOutcomeKind::Unchanged
            {
                outcome.kind = TagWriteOutcomeKind::ChangedSinceReview;
            }
        }
    }

    let empty_images = HashMap::new();
    let mut done_count = outcomes_by_file.len();

    for (album, group_targets) in grouped_albums {
        let mut valid_targets = Vec::with_capacity(group_targets.len());
        for target in group_targets {
            if let Some((changed_file, reason)) = stale_groups.get(&target.group_ordinal) {
                let kind = if *changed_file == Some(target.file) {
                    TagWriteOutcomeKind::ChangedSinceReview
                } else {
                    TagWriteOutcomeKind::Skipped(reason.clone())
                };
                outcomes_by_file.insert(
                    target.file,
                    TagWriteFileOutcome {
                        file: target.file,
                        title: target.title.clone(),
                        kind,
                        backup: None,
                    },
                );
                done_count += 1;
            } else {
                valid_targets.push(target);
            }
        }
        if valid_targets.is_empty() {
            continue;
        }
        let group_targets = valid_targets;

        let plans: Vec<TargetPlan> = group_targets
            .iter()
            .map(|t| TargetPlan {
                patch: TagPatch {
                    target: t.file,
                    reviewed: t.reviewed.clone().expect("checked reviewed"),
                    fields: t.changes.clone(),
                    artwork: Vec::new(),
                },
                path: t.path.clone().expect("checked path"),
            })
            .collect();

        let stored_targets: Vec<StoredTarget> = plans
            .iter()
            .map(|p| StoredTarget {
                patch: p.patch.clone(),
                path: p.path.clone(),
            })
            .collect();

        let job_id = match storage.create_tag_write(NewTagWrite {
            album,
            retry_of: previous_jobs.get(&album).copied(),
            targets: stored_targets,
            images: Vec::new(),
            sidecars: Vec::new(),
        }) {
            Ok(id) => id,
            Err(error) => {
                for target in group_targets {
                    outcomes_by_file.insert(
                        target.file,
                        TagWriteFileOutcome {
                            file: target.file,
                            title: target.title.clone(),
                            kind: TagWriteOutcomeKind::Failed(format!(
                                "Can't create tag-write job: {error}"
                            )),
                            backup: None,
                        },
                    );
                    retry_targets.push((*target).clone());
                }
                continue;
            }
        };

        if let Err(error) = storage.start_tag_write(job_id) {
            for target in group_targets {
                outcomes_by_file.insert(
                    target.file,
                    TagWriteFileOutcome {
                        file: target.file,
                        title: target.title.clone(),
                        kind: TagWriteOutcomeKind::Failed(format!(
                            "Can't start tag-write job: {error}"
                        )),
                        backup: None,
                    },
                );
                retry_targets.push((*target).clone());
            }
            continue;
        }
        new_jobs.insert(album, job_id);

        let target_map: HashMap<MediaFileId, &TagWriteTarget> =
            group_targets.iter().map(|t| (t.file, *t)).collect();
        let mut ledger = ReplayGainLedger {
            storage,
            job: job_id,
            targets: &target_map,
            outcomes: &mut outcomes_by_file,
            retry_targets: &mut retry_targets,
            done: &mut done_count,
            total,
            on_progress: &mut on_progress,
        };

        let result = job::run(
            job::Job {
                id: job_id,
                targets: &plans,
                sidecars: &[],
                images: &empty_images,
                backup_dir: backups_root,
            },
            &mut ledger,
            &|path| is_open(in_use, path),
            cancel,
            &NoHooks,
        );
        let cancelled = matches!(result, Ok(false)) || cancel.is_cancelled();
        let _ = storage.finish_tag_write(job_id, cancelled);

        // Any targets that remained Pending (for example due to cancellation or a ledger error)
        // stay retryable and appear in the report.
        for target in group_targets {
            if let std::collections::hash_map::Entry::Vacant(slot) =
                outcomes_by_file.entry(target.file)
            {
                let kind = if cancelled {
                    TagWriteOutcomeKind::Deferred("Cancelled before write".into())
                } else if let Err(ref error) = result {
                    TagWriteOutcomeKind::Failed(error.clone())
                } else {
                    TagWriteOutcomeKind::Deferred("Did not finish".into())
                };
                slot.insert(TagWriteFileOutcome {
                    file: target.file,
                    title: target.title.clone(),
                    kind,
                    backup: None,
                });
                retry_targets.push((*target).clone());
            }
        }
    }

    on_progress("", total, total);
    let outcomes = targets
        .iter()
        .filter_map(|t| outcomes_by_file.remove(&t.file))
        .collect();
    TagWriteReport {
        scan,
        outcomes,
        retry_targets,
        previous_jobs: new_jobs,
    }
}

struct ReplayGainLedger<'a, F> {
    storage: &'a Storage,
    job: JobId,
    targets: &'a HashMap<MediaFileId, &'a TagWriteTarget>,
    outcomes: &'a mut HashMap<MediaFileId, TagWriteFileOutcome>,
    retry_targets: &'a mut Vec<TagWriteTarget>,
    done: &'a mut usize,
    total: usize,
    on_progress: &'a mut F,
}

impl<F: FnMut(&str, usize, usize)> Ledger for ReplayGainLedger<'_, F> {
    fn target(&mut self, file: MediaFileId, state: &TargetState) -> Result<(), String> {
        self.storage
            .record_tag_target(self.job, file, to_storage_state(state))
            .map_err(|e| e.to_string())?;

        let Some(&target) = self.targets.get(&file) else {
            return Ok(());
        };
        if matches!(state, TargetState::Replacing { .. }) {
            (self.on_progress)(&target.title, *self.done, self.total);
            return Ok(());
        }

        let (kind, backup) = match state {
            TargetState::Written { signature, backup } => {
                if let (Some(old_digest), Some(path)) = (target.old_full_digest, &target.path) {
                    let sampled = parabolica_library::index::sampled_digest(path, signature).ok();
                    let _ = self.storage.retarget_verified_tag_write(
                        file,
                        old_digest,
                        signature.clone(),
                        sampled,
                    );
                }
                (TagWriteOutcomeKind::Written, Some(backup.clone()))
            }
            TargetState::Unchanged => (TagWriteOutcomeKind::Unchanged, None),
            TargetState::Changed => (TagWriteOutcomeKind::ChangedSinceReview, None),
            TargetState::Deferred { reason } => {
                self.retry_targets.push((*target).clone());
                (TagWriteOutcomeKind::Deferred(reason.clone()), None)
            }
            TargetState::Failed { reason } => {
                self.retry_targets.push((*target).clone());
                (TagWriteOutcomeKind::Failed(reason.clone()), None)
            }
            TargetState::Pending | TargetState::Replacing { .. } | TargetState::Restored { .. } => {
                return Ok(());
            }
        };

        self.outcomes.insert(
            file,
            TagWriteFileOutcome {
                file,
                title: target.title.clone(),
                kind,
                backup,
            },
        );
        *self.done += 1;
        (self.on_progress)(&target.title, *self.done, self.total);
        Ok(())
    }

    fn sidecar(&mut self, _: usize, _: &SidecarState) -> Result<(), String> {
        Ok(())
    }
}

fn to_storage_state(state: &TargetState) -> TagTargetState {
    match state {
        TargetState::Pending => TagTargetState::Pending,
        TargetState::Replacing { backup, expected } => TagTargetState::Replacing {
            backup: backup.clone(),
            expected: expected.clone(),
        },
        TargetState::Written { signature, backup } => TagTargetState::Written {
            signature: signature.clone(),
            backup: backup.clone(),
        },
        TargetState::Unchanged => TagTargetState::Unchanged,
        TargetState::Changed => TagTargetState::Changed,
        TargetState::Deferred { reason } => TagTargetState::Deferred {
            reason: reason.clone(),
        },
        TargetState::Failed { reason } => TagTargetState::Failed {
            reason: reason.clone(),
        },
        TargetState::Restored { signature } => TagTargetState::Restored {
            signature: signature.clone(),
        },
    }
}

fn skipped(
    file: MediaFileId,
    group_ordinal: usize,
    album: Option<ReleaseId>,
    title: String,
    path: Option<PathBuf>,
    reason: String,
) -> TagWriteTarget {
    TagWriteTarget {
        file,
        group_ordinal,
        album,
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
    fn explicit_flac_tag_write_round_trips_persists_ledger_and_retargets_app_library() {
        let (dir, storage, scan_id, paths) = setup_scanned_album();
        let pcm_before: Vec<Vec<f64>> = paths.iter().map(|p| decode_all(p)).collect();
        let preview = review(&storage, scan_id).unwrap();
        assert_eq!(preview.writable_count(), 2);
        assert!(preview.include_album);
        let album = preview.targets[0].album.unwrap();

        let in_use = Mutex::new(Some(paths[0].clone()));
        let report = execute(
            &storage,
            &preview.targets,
            scan_id,
            &HashMap::new(),
            &dir.path().join("tag-backups"),
            &in_use,
            &CancelToken::new(),
            |_, _, _| {},
        );
        assert_eq!(report.written_count(), 1);
        assert_eq!(report.deferred_count(), 1);
        assert!(report.has_unfinished());

        // Verify the shared tag-write ledger persisted the first job and its outcomes.
        let history = storage.tag_writes(album).unwrap();
        assert_eq!(history.len(), 1);
        let first_job = history[0].id;
        assert!(
            history[0].targets.iter().any(
                |(_, s)| matches!(s, TagTargetState::Written { backup, .. } if backup.exists())
            )
        );
        assert!(
            history[0]
                .targets
                .iter()
                .any(|(_, s)| matches!(s, TagTargetState::Deferred { .. }))
        );

        // Stop playback on the deferred file and retry unfinished targets.
        *in_use.lock().unwrap() = None;
        let retry = execute(
            &storage,
            &report.retry_targets,
            scan_id,
            &report.previous_jobs,
            &dir.path().join("tag-backups"),
            &in_use,
            &CancelToken::new(),
            |_, _, _| {},
        );
        assert_eq!(retry.written_count(), 1);
        assert!(!retry.has_unfinished());

        // Retry created a linked job referencing `first_job`.
        let history = storage.tag_writes(album).unwrap();
        assert_eq!(history.len(), 2);
        assert!(history.iter().any(|r| r.retry_of == Some(first_job)));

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

        // App library analysis stayed valid and matches current file fingerprints.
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
    fn external_modification_rejects_whole_album_group_at_review_and_execute() {
        // 1. Mutation after review refuses the entire album group so obsolete album tags are never
        //    written into unchanged siblings.
        let (dir, storage, scan_id, paths) = setup_scanned_album();
        let preview = review(&storage, scan_id).unwrap();
        assert_eq!(preview.writable_count(), 2);

        let mut bytes = fs::read(&paths[0]).unwrap();
        bytes.push(0);
        fs::write(&paths[0], bytes).unwrap();

        let in_use = Mutex::new(None);
        let report = execute(
            &storage,
            &preview.targets,
            scan_id,
            &HashMap::new(),
            &dir.path().join("tag-backups"),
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
        assert_eq!(report.written_count(), 0);

        // 2. Mutation before review rejects the whole album group during review as well.
        let (_dir2, storage2, scan_id2, paths2) = setup_scanned_album();
        let mut bytes2 = fs::read(&paths2[0]).unwrap();
        bytes2.push(0);
        fs::write(&paths2[0], bytes2).unwrap();

        let stale_preview = review(&storage2, scan_id2).unwrap();
        assert_eq!(stale_preview.writable_count(), 0);
        assert_eq!(stale_preview.skipped_count(), 2);

        // 3. Mutation of a previously-written contributor (excluded from retry_targets) before
        //    retry also blocks writing obsolete album tags into the deferred sibling.
        let (dir3, storage3, scan_id3, paths3) = setup_scanned_album();
        let preview3 = review(&storage3, scan_id3).unwrap();
        let in_use3 = Mutex::new(Some(paths3[1].clone()));
        let first_attempt = execute(
            &storage3,
            &preview3.targets,
            scan_id3,
            &HashMap::new(),
            &dir3.path().join("tag-backups"),
            &in_use3,
            &CancelToken::new(),
            |_, _, _| {},
        );
        assert_eq!(first_attempt.written_count(), 1);
        assert_eq!(first_attempt.deferred_count(), 1);

        let mut bytes3 = fs::read(&paths3[0]).unwrap();
        bytes3.push(0);
        fs::write(&paths3[0], bytes3).unwrap();

        *in_use3.lock().unwrap() = None;
        let retry_report = execute(
            &storage3,
            &first_attempt.retry_targets,
            scan_id3,
            &first_attempt.previous_jobs,
            &dir3.path().join("tag-backups"),
            &in_use3,
            &CancelToken::new(),
            |_, _, _| {},
        );
        assert_eq!(retry_report.written_count(), 0);
        assert!(
            retry_report
                .outcomes
                .iter()
                .any(|o| matches!(o.kind, TagWriteOutcomeKind::Skipped(_)))
        );
    }
}
