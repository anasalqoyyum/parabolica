//! What the host does when its browser processes fail, with a bound on repeated attempts.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::playback::BackendFailure;

/// A WebView2 process failure, reduced to what recovery depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProcessFailure {
    BrowserExited,
    PageRendererExited,
    PageUnresponsive,
    PlayerFrameExited,
    /// GPU, utility and helper processes. The runtime restarts them.
    Auxiliary,
}

impl ProcessFailure {
    /// The failure that affects playback, or `None` when the runtime handles it.
    pub fn backend_failure(self) -> Option<BackendFailure> {
        match self {
            Self::BrowserExited => Some(BackendFailure::BrowserExited),
            Self::PageRendererExited => Some(BackendFailure::PageExited),
            Self::PageUnresponsive => Some(BackendFailure::PageUnresponsive),
            Self::PlayerFrameExited => Some(BackendFailure::PlayerFrameExited),
            Self::Auxiliary => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Reload the player page in the existing WebView.
    Reload,
    /// Wait for the browser process to exit, then create a new WebView on the same profile.
    Recreate,
    /// Stop trying and report a terminal error.
    GiveUp,
}

/// Allows at most `limit` recoveries within `window`.
#[derive(Debug, Clone)]
pub struct RecoveryPolicy {
    limit: usize,
    window: Duration,
    recent: VecDeque<Instant>,
}

impl Default for RecoveryPolicy {
    fn default() -> Self {
        Self::new(3, Duration::from_secs(60))
    }
}

impl RecoveryPolicy {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            recent: VecDeque::with_capacity(limit),
        }
    }

    pub fn on_failure(&mut self, failure: BackendFailure, now: Instant) -> RecoveryAction {
        while self
            .recent
            .front()
            .is_some_and(|&at| now.saturating_duration_since(at) >= self.window)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= self.limit {
            return RecoveryAction::GiveUp;
        }
        self.recent.push_back(now);
        match failure {
            BackendFailure::BrowserExited => RecoveryAction::Recreate,
            BackendFailure::PageExited
            | BackendFailure::PageUnresponsive
            | BackendFailure::PlayerFrameExited
            | BackendFailure::PageLoadFailed
            | BackendFailure::ApiUnavailable => RecoveryAction::Reload,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_exit_recreates_and_page_failures_reload() {
        let now = Instant::now();
        let mut policy = RecoveryPolicy::new(10, Duration::from_secs(60));
        assert_eq!(
            policy.on_failure(BackendFailure::BrowserExited, now),
            RecoveryAction::Recreate
        );
        for failure in [
            BackendFailure::PageExited,
            BackendFailure::PageUnresponsive,
            BackendFailure::PlayerFrameExited,
            BackendFailure::PageLoadFailed,
            BackendFailure::ApiUnavailable,
        ] {
            assert_eq!(policy.on_failure(failure, now), RecoveryAction::Reload);
        }
    }

    #[test]
    fn auxiliary_process_exits_do_not_trigger_recovery() {
        assert_eq!(ProcessFailure::Auxiliary.backend_failure(), None);
        assert_eq!(
            ProcessFailure::BrowserExited.backend_failure(),
            Some(BackendFailure::BrowserExited)
        );
        assert_eq!(
            ProcessFailure::PlayerFrameExited.backend_failure(),
            Some(BackendFailure::PlayerFrameExited)
        );
    }

    #[test]
    fn gives_up_after_the_limit_within_the_window() {
        let start = Instant::now();
        let mut policy = RecoveryPolicy::new(2, Duration::from_secs(60));
        assert_eq!(
            policy.on_failure(BackendFailure::PageExited, start),
            RecoveryAction::Reload
        );
        assert_eq!(
            policy.on_failure(BackendFailure::PageExited, start + Duration::from_secs(1)),
            RecoveryAction::Reload
        );
        assert_eq!(
            policy.on_failure(
                BackendFailure::BrowserExited,
                start + Duration::from_secs(2)
            ),
            RecoveryAction::GiveUp
        );
    }

    #[test]
    fn old_failures_leave_the_window() {
        let start = Instant::now();
        let mut policy = RecoveryPolicy::new(1, Duration::from_secs(60));
        assert_eq!(
            policy.on_failure(BackendFailure::PageExited, start),
            RecoveryAction::Reload
        );
        assert_eq!(
            policy.on_failure(BackendFailure::PageExited, start + Duration::from_secs(59)),
            RecoveryAction::GiveUp
        );
        assert_eq!(
            policy.on_failure(
                BackendFailure::BrowserExited,
                start + Duration::from_secs(61)
            ),
            RecoveryAction::Recreate
        );
    }
}
