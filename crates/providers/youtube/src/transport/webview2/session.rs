//! [`ProviderPlaybackSession`] over the WebView2 player host.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use parabolica_domain::provider::ProviderItemRef;
use raw_window_handle::HasWindowHandle;

use super::host::{Bounds, HostError, HostEvent, HostOptions, PlayerHost};
use crate::playback::{
    BackendFailure, Generation, ProviderPlaybackSession, SessionError, SessionEvent, TerminalError,
};
use crate::transport::navigation::HostContent;
use crate::transport::protocol::{HostCommand, PageEvent};
use crate::transport::recovery::{RecoveryAction, RecoveryPolicy};
use crate::transport::session::SessionTracker;

const DIAGNOSTIC_LIMIT: usize = 256;

#[derive(Debug)]
pub struct WebView2PlaybackSession {
    host: PlayerHost,
    receiver: Receiver<HostEvent>,
    tracker: SessionTracker,
    policy: RecoveryPolicy,
    events: VecDeque<SessionEvent>,
    diagnostics: VecDeque<HostEvent>,
}

impl WebView2PlaybackSession {
    /// Shows the player page in `parent`. `options.content` must be [`HostContent::Player`].
    pub fn create(
        parent: &impl HasWindowHandle,
        bounds: Bounds,
        options: HostOptions,
        mut policy: RecoveryPolicy,
    ) -> Result<Self, HostError> {
        debug_assert_eq!(options.content, HostContent::Player);
        let (sender, receiver) = mpsc::channel();
        let host = PlayerHost::create(parent, bounds, options, sender)?;
        policy.page_loading(Instant::now());
        Ok(Self {
            host,
            receiver,
            tracker: SessionTracker::default(),
            policy,
            events: VecDeque::new(),
            diagnostics: VecDeque::new(),
        })
    }

    /// Continues the generations of the session this one replaces, so its late events never
    /// match this session's items. Call it before the first load.
    #[must_use]
    pub fn continuing_after(mut self, previous: Generation) -> Self {
        self.tracker = SessionTracker::after(previous);
        self
    }

    /// The generation of the last item loaded or cued.
    pub fn generation(&self) -> Generation {
        self.tracker.generation()
    }

    pub fn host(&self) -> &PlayerHost {
        &self.host
    }

    pub fn host_mut(&mut self) -> &mut PlayerHost {
        &mut self.host
    }

    /// The raw host events seen so far, oldest first, for logs and diagnostics.
    pub fn take_diagnostics(&mut self) -> Vec<HostEvent> {
        self.diagnostics.drain(..).collect()
    }

    /// Closes the WebView, waits for the browser to exit and deletes a disposable profile.
    pub fn close(self) -> Result<(), HostError> {
        self.host.close()
    }

    fn start(
        &mut self,
        item: ProviderItemRef,
        start: Duration,
        play: bool,
    ) -> Result<Generation, SessionError> {
        let message = self.tracker.begin(item, start, play)?;
        self.host.post(&message).map_err(|_| SessionError::Host)?;
        Ok(message.generation)
    }

    fn send(&mut self, command: HostCommand, playing: Option<bool>) -> Result<(), SessionError> {
        let message = self.tracker.command(command, playing)?;
        self.host.post(&message).map_err(|_| SessionError::Host)
    }

    /// Pauses a player that is no longer displayed. While the page loads or recovers, the item
    /// it restores is cued instead.
    pub fn pause_hidden(&mut self) -> Result<(), SessionError> {
        match self.tracker.pause_hidden()? {
            Some(message) => self.host.post(&message).map_err(|_| SessionError::Host),
            None => Ok(()),
        }
    }

    fn handle(&mut self, event: HostEvent) {
        if self.diagnostics.len() == DIAGNOSTIC_LIMIT {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(event.clone());
        if self.tracker.terminal().is_some() {
            return;
        }
        let failure = match event {
            HostEvent::Page(message) if message.event == PageEvent::ApiUnavailable => {
                Some(BackendFailure::ApiUnavailable)
            }
            HostEvent::Page(message) => {
                let ready = message.event == PageEvent::Ready;
                if ready {
                    self.policy.page_ready();
                }
                if let Some(event) = self.tracker.accept(message) {
                    self.events.push_back(event);
                }
                if ready
                    && let Some(message) = self.tracker.restore()
                    && self.host.post(&message).is_err()
                {
                    self.recover(BackendFailure::PageExited);
                }
                None
            }
            HostEvent::NavigationFailed { .. } => Some(BackendFailure::PageLoadFailed),
            HostEvent::ProcessFailed(failure) => failure.backend_failure(),
            _ => None,
        };
        if let Some(failure) = failure {
            self.recover(failure);
        }
    }

    fn recover(&mut self, failure: BackendFailure) {
        self.tracker.page_reset();
        let result = match self.policy.on_failure(failure, Instant::now()) {
            RecoveryAction::Reload => self.host.reload(),
            RecoveryAction::Recreate => self.host.recreate(),
            RecoveryAction::GiveUp => {
                let event = self.tracker.fail(TerminalError::RecoveryExhausted(failure));
                self.events.push_back(event);
                return;
            }
        };
        match result {
            Ok(()) => self.events.push_back(SessionEvent::Recovering(failure)),
            Err(HostError::RuntimeUnavailable) => {
                let event = self.tracker.fail(TerminalError::RuntimeUnavailable);
                self.events.push_back(event);
            }
            Err(_) => {
                let event = self.tracker.fail(TerminalError::RecoveryExhausted(failure));
                self.events.push_back(event);
            }
        }
    }
}

impl ProviderPlaybackSession for WebView2PlaybackSession {
    fn item(&self) -> Option<&ProviderItemRef> {
        self.tracker.item()
    }

    fn load(&mut self, item: ProviderItemRef, start: Duration) -> Result<Generation, SessionError> {
        self.start(item, start, true)
    }

    fn cue(&mut self, item: ProviderItemRef, start: Duration) -> Result<Generation, SessionError> {
        self.start(item, start, false)
    }

    fn play(&mut self) -> Result<(), SessionError> {
        self.send(HostCommand::Play, Some(true))
    }

    fn pause(&mut self) -> Result<(), SessionError> {
        self.send(HostCommand::Pause, Some(false))
    }

    fn seek(&mut self, position: Duration) -> Result<(), SessionError> {
        self.send(HostCommand::Seek(position), None)
    }

    fn stop(&mut self) -> Result<(), SessionError> {
        self.send(HostCommand::Stop, Some(false))
    }

    fn poll_event(&mut self) -> Option<SessionEvent> {
        while let Ok(event) = self.receiver.try_recv() {
            self.handle(event);
        }
        if self.tracker.terminal().is_none() && self.policy.ready_overdue(Instant::now()) {
            self.recover(BackendFailure::ReadyTimeout);
        }
        self.events.pop_front()
    }
}
