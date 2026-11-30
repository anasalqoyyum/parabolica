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

/// How long a loading or recovering player page may take to report `Ready`.
pub const READY_TIMEOUT: Duration = Duration::from_secs(15);

/// Allows at most `limit` recoveries within `window`, and treats a page that does not report
/// `Ready` within the ready timeout as failed. Repeated ready timeouts exhaust the policy only
/// when `limit` timeouts fit in `window`.
#[derive(Debug, Clone)]
pub struct RecoveryPolicy {
    limit: usize,
    window: Duration,
    recent: VecDeque<Instant>,
    ready_timeout: Duration,
    /// When the loading page must have reported `Ready`. `None` once it has, or after giving up.
    ready_deadline: Option<Instant>,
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
            ready_timeout: READY_TIMEOUT,
            ready_deadline: None,
        }
    }

    #[must_use]
    pub fn with_ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }

    /// The page started loading at `now` and must report `Ready` within the ready timeout.
    pub fn page_loading(&mut self, now: Instant) {
        self.ready_deadline = Some(now + self.ready_timeout);
    }

    pub fn page_ready(&mut self) {
        self.ready_deadline = None;
    }

    /// Whether the loading page missed its deadline for reporting `Ready`. The caller recovers
    /// it with [`BackendFailure::ReadyTimeout`].
    pub fn ready_overdue(&self, now: Instant) -> bool {
        self.ready_deadline.is_some_and(|deadline| now >= deadline)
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
            self.ready_deadline = None;
            return RecoveryAction::GiveUp;
        }
        self.recent.push_back(now);
        // A reloaded or recreated page has to report `Ready` again.
        self.page_loading(now);
        match failure {
            BackendFailure::BrowserExited => RecoveryAction::Recreate,
            BackendFailure::PageExited
            | BackendFailure::PageUnresponsive
            | BackendFailure::PlayerFrameExited
            | BackendFailure::PageLoadFailed
            | BackendFailure::ApiUnavailable
            | BackendFailure::ReadyTimeout => RecoveryAction::Reload,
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
            BackendFailure::ReadyTimeout,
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

    /// Polls `policy` once per second from `start` until it gives up, like the session's service
    /// loop, and returns when each ready timeout fired and what it did.
    fn ready_timeouts(policy: &mut RecoveryPolicy, start: Instant) -> Vec<(u64, RecoveryAction)> {
        let mut fired = Vec::new();
        for second in 1..=600 {
            let now = start + Duration::from_secs(second);
            if policy.ready_overdue(now) {
                let action = policy.on_failure(BackendFailure::ReadyTimeout, now);
                fired.push((second, action));
                if action == RecoveryAction::GiveUp {
                    break;
                }
            }
        }
        fired
    }

    #[test]
    fn a_page_that_never_gets_ready_is_reloaded_until_the_policy_gives_up() {
        let start = Instant::now();
        let mut policy = RecoveryPolicy::default();
        policy.page_loading(start);
        assert!(!policy.ready_overdue(start + READY_TIMEOUT - Duration::from_millis(1)));

        assert_eq!(
            ready_timeouts(&mut policy, start),
            [
                (15, RecoveryAction::Reload),
                (30, RecoveryAction::Reload),
                (45, RecoveryAction::Reload),
                (60, RecoveryAction::GiveUp),
            ]
        );
        assert!(!policy.ready_overdue(start + Duration::from_secs(600)));
    }

    #[test]
    fn ready_stops_the_timeout_until_the_next_recovery() {
        let start = Instant::now();
        let mut policy = RecoveryPolicy::new(3, Duration::from_secs(60))
            .with_ready_timeout(Duration::from_secs(5));
        policy.page_loading(start);
        policy.page_ready();
        assert!(!policy.ready_overdue(start + Duration::from_secs(60)));

        let crash = start + Duration::from_secs(60);
        assert_eq!(
            policy.on_failure(BackendFailure::PageExited, crash),
            RecoveryAction::Reload
        );
        assert!(!policy.ready_overdue(crash + Duration::from_secs(4)));
        assert!(policy.ready_overdue(crash + Duration::from_secs(5)));
    }
}
