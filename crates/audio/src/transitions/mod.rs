//! Deterministic local playback order. Queue identity and shuffle policy belong to the caller.

use std::collections::HashMap;

use parabolica_domain::gain::ResolvedReplayGain;
use parabolica_domain::ids::QueueEntryId;
use parabolica_domain::queue::RepeatMode;
use parabolica_domain::source::ResolvedSource;

#[derive(Debug, Clone)]
pub struct PlaybackSequence {
    pub(crate) entries: Vec<(QueueEntryId, ResolvedSource)>,
    pub(crate) gains: HashMap<QueueEntryId, ResolvedReplayGain>,
    pub(crate) require_resolved_gains: bool,
    pub(crate) repeat: RepeatMode,
    detached: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SequenceError {
    #[error("the playback sequence is empty")]
    Empty,
    #[error("queue entry {0} occurs twice in the playback sequence")]
    Duplicate(QueueEntryId),
    #[error("queue entry {0} is not in the playback sequence")]
    Missing(QueueEntryId),
}

impl PlaybackSequence {
    pub fn new(
        entries: Vec<(QueueEntryId, ResolvedSource)>,
        repeat: RepeatMode,
    ) -> Result<Self, SequenceError> {
        if entries.is_empty() {
            return Err(SequenceError::Empty);
        }
        let mut seen = std::collections::HashSet::with_capacity(entries.len());
        for (id, _) in &entries {
            if !seen.insert(*id) {
                return Err(SequenceError::Duplicate(*id));
            }
        }
        Ok(Self {
            entries,
            gains: HashMap::new(),
            require_resolved_gains: false,
            repeat,
            detached: false,
        })
    }

    pub fn with_gains(mut self, gains: HashMap<QueueEntryId, ResolvedReplayGain>) -> Self {
        self.gains = gains;
        self
    }

    /// Require every transitioned entry to have a resolved ReplayGain entry before the decoder
    /// advances into it, preventing unresolved entries from silently playing bypassed.
    pub fn with_require_resolved_gains(mut self, require: bool) -> Self {
        self.require_resolved_gains = require;
        self
    }

    pub(crate) fn set_require_resolved_gains(&mut self, require: bool) {
        self.require_resolved_gains = require;
    }

    pub fn gain_for(&self, entry: QueueEntryId) -> Option<&ResolvedReplayGain> {
        self.gains.get(&entry)
    }

    pub(crate) fn set_gains(&mut self, gains: HashMap<QueueEntryId, ResolvedReplayGain>) {
        self.gains = gains;
    }

    pub fn merge_gains(&mut self, gains: HashMap<QueueEntryId, ResolvedReplayGain>) {
        self.gains.extend(gains);
    }

    pub fn entries(&self) -> &[(QueueEntryId, ResolvedSource)] {
        &self.entries
    }

    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    pub(crate) fn prepend_detached(&mut self, entry: QueueEntryId, source: ResolvedSource) {
        self.entries.insert(0, (entry, source));
        self.detached = true;
    }

    pub(crate) fn index(&self, entry: QueueEntryId) -> Result<usize, SequenceError> {
        self.entries
            .iter()
            .position(|(id, _)| *id == entry)
            .ok_or(SequenceError::Missing(entry))
    }

    pub(crate) fn next(&self, index: usize) -> Option<usize> {
        if self.detached && index == 0 {
            return Some(1);
        }
        match self.repeat {
            RepeatMode::One => Some(index),
            _ if index + 1 < self.entries.len() => Some(index + 1),
            RepeatMode::All => Some(usize::from(self.detached)),
            _ => None,
        }
    }
}
