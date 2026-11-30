//! Platform-independent session state for a browser-hosted player: the current item and
//! generation, readiness, and which page events still apply.

use std::time::Duration;

use parabolica_domain::provider::{ProviderId, ProviderItemRef};

use super::protocol::{HostCommand, PageEvent, PageMessage, VideoId};
use crate::playback::{Generation, PlayerState, SessionError, SessionEvent, TerminalError};

#[derive(Debug, Clone)]
struct CurrentItem {
    item: ProviderItemRef,
    video: VideoId,
}

#[derive(Debug, Default)]
pub struct SessionTracker {
    generation: Generation,
    current: Option<CurrentItem>,
    ready: bool,
    state: Option<PlayerState>,
    position: Duration,
    wants_playing: bool,
    terminal: Option<TerminalError>,
}

/// The YouTube video a provider item names.
pub fn video_for(item: &ProviderItemRef) -> Result<VideoId, SessionError> {
    if item.provider != ProviderId::YouTubeMusic {
        return Err(SessionError::UnsupportedItem);
    }
    VideoId::parse(&item.item.0).map_err(|_| SessionError::UnsupportedItem)
}

impl SessionTracker {
    pub fn item(&self) -> Option<&ProviderItemRef> {
        self.current.as_ref().map(|current| &current.item)
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn state(&self) -> Option<PlayerState> {
        self.state
    }

    pub fn position(&self) -> Duration {
        self.position
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn terminal(&self) -> Option<TerminalError> {
        self.terminal
    }

    /// Starts a new generation for `item` and returns the command that loads it.
    pub fn begin(
        &mut self,
        item: ProviderItemRef,
        start: Duration,
        play: bool,
    ) -> Result<(Generation, HostCommand), SessionError> {
        if let Some(error) = self.terminal {
            return Err(SessionError::Terminal(error));
        }
        let video = video_for(&item)?;
        self.generation = self.generation.next();
        self.current = Some(CurrentItem {
            item,
            video: video.clone(),
        });
        self.state = None;
        self.position = start;
        self.wants_playing = play;
        let command = if play {
            HostCommand::Load { video, start }
        } else {
            HostCommand::Cue { video, start }
        };
        Ok((self.generation, command))
    }

    /// The generation a transport command applies to. `playing` records the caller's intent
    /// so recovery restores it; `None` leaves it unchanged.
    pub fn command(&mut self, playing: Option<bool>) -> Result<Generation, SessionError> {
        if let Some(error) = self.terminal {
            return Err(SessionError::Terminal(error));
        }
        if self.current.is_none() {
            return Err(SessionError::NoItem);
        }
        if !self.ready {
            return Err(SessionError::NotReady);
        }
        if let Some(playing) = playing {
            self.wants_playing = playing;
        }
        Ok(self.generation)
    }

    /// The page was reloaded or recreated: it is not ready and has forgotten the item.
    pub fn page_reset(&mut self) {
        self.ready = false;
    }

    /// The command that restores the current item after a page reset, at its last position and
    /// with the last requested play/pause intent. The generation is unchanged.
    pub fn restore_command(&self) -> Option<HostCommand> {
        let current = self.current.as_ref()?;
        let video = current.video.clone();
        let start = self.position;
        Some(if self.wants_playing {
            HostCommand::Load { video, start }
        } else {
            HostCommand::Cue { video, start }
        })
    }

    pub fn fail(&mut self, error: TerminalError) -> SessionEvent {
        self.terminal = Some(error);
        self.ready = false;
        SessionEvent::Terminal(error)
    }

    /// Applies a validated page message and returns the event it produces, if it still applies.
    pub fn accept(&mut self, message: PageMessage) -> Option<SessionEvent> {
        if self.terminal.is_some() {
            return None;
        }
        if message.event == PageEvent::Ready {
            self.ready = true;
            return Some(SessionEvent::Ready);
        }
        if self.current.is_none() || message.generation != self.generation {
            return None;
        }
        let generation = self.generation;
        match message.event {
            PageEvent::Ready | PageEvent::ApiUnavailable => None,
            PageEvent::State {
                state,
                position,
                duration,
            } => {
                self.state = Some(state);
                self.position = position;
                if state == PlayerState::Ended {
                    self.wants_playing = false;
                }
                Some(SessionEvent::State {
                    generation,
                    state,
                    position,
                    duration,
                })
            }
            PageEvent::Progress { position, duration } => {
                if !matches!(
                    self.state,
                    Some(PlayerState::Playing | PlayerState::Buffering)
                ) {
                    return None;
                }
                self.position = position;
                Some(SessionEvent::Progress {
                    generation,
                    position,
                    duration,
                })
            }
            PageEvent::Error(error) => {
                self.wants_playing = false;
                Some(SessionEvent::Error { generation, error })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use parabolica_domain::provider::ProviderItemId;

    use super::*;
    use crate::playback::{BackendFailure, PlayerError};

    fn item(id: &str) -> ProviderItemRef {
        ProviderItemRef {
            provider: ProviderId::YouTubeMusic,
            item: ProviderItemId(id.to_owned()),
        }
    }

    fn message(generation: Generation, event: PageEvent) -> PageMessage {
        PageMessage { generation, event }
    }

    fn state(state: PlayerState, seconds: u64) -> PageEvent {
        PageEvent::State {
            state,
            position: Duration::from_secs(seconds),
            duration: Duration::from_secs(600),
        }
    }

    fn progress(seconds: u64) -> PageEvent {
        PageEvent::Progress {
            position: Duration::from_secs(seconds),
            duration: Duration::from_secs(600),
        }
    }

    fn ready_tracker() -> SessionTracker {
        let mut tracker = SessionTracker::default();
        assert_eq!(
            tracker.accept(message(Generation::default(), PageEvent::Ready)),
            Some(SessionEvent::Ready)
        );
        tracker
    }

    #[test]
    fn rejects_items_that_are_not_youtube_videos() {
        let mut tracker = ready_tracker();
        let discogs = ProviderItemRef {
            provider: ProviderId::Discogs,
            item: ProviderItemId("M7lc1UVf-VE".to_owned()),
        };
        assert_eq!(
            tracker.begin(discogs, Duration::ZERO, true).unwrap_err(),
            SessionError::UnsupportedItem
        );
        assert_eq!(
            tracker
                .begin(item("not a video"), Duration::ZERO, true)
                .unwrap_err(),
            SessionError::UnsupportedItem
        );
        assert_eq!(tracker.generation(), Generation::default());
    }

    #[test]
    fn each_item_starts_a_new_generation_and_drops_stale_events() {
        let mut tracker = ready_tracker();
        let (first, command) = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        assert!(matches!(command, HostCommand::Load { .. }));
        let (second, command) = tracker
            .begin(item("abc_DEF-123"), Duration::from_secs(5), false)
            .unwrap();
        assert!(matches!(command, HostCommand::Cue { .. }));
        assert!(second > first);

        assert_eq!(
            tracker.accept(message(first, state(PlayerState::Playing, 3))),
            None
        );
        assert_eq!(tracker.accept(message(first, progress(4))), None);
        assert_eq!(tracker.state(), None);
        assert_eq!(tracker.position(), Duration::from_secs(5));

        assert!(matches!(
            tracker.accept(message(second, state(PlayerState::Cued, 5))),
            Some(SessionEvent::State {
                state: PlayerState::Cued,
                ..
            })
        ));
    }

    #[test]
    fn progress_applies_only_while_playing() {
        let mut tracker = ready_tracker();
        let (generation, _) = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        assert_eq!(tracker.accept(message(generation, progress(1))), None);

        tracker.accept(message(generation, state(PlayerState::Playing, 0)));
        assert!(matches!(
            tracker.accept(message(generation, progress(2))),
            Some(SessionEvent::Progress { .. })
        ));
        assert_eq!(tracker.position(), Duration::from_secs(2));

        tracker.accept(message(generation, state(PlayerState::Paused, 2)));
        assert_eq!(tracker.accept(message(generation, progress(3))), None);
        assert_eq!(tracker.position(), Duration::from_secs(2));
    }

    #[test]
    fn commands_need_an_item_and_a_ready_page() {
        let mut tracker = SessionTracker::default();
        assert_eq!(tracker.command(None), Err(SessionError::NoItem));
        let (generation, _) = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        assert_eq!(tracker.command(None), Err(SessionError::NotReady));
        tracker.accept(message(Generation::default(), PageEvent::Ready));
        assert_eq!(tracker.command(Some(false)), Ok(generation));
    }

    #[test]
    fn restores_the_item_at_its_last_position_and_intent_after_a_reset() {
        let mut tracker = ready_tracker();
        let (generation, _) = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        tracker.accept(message(generation, state(PlayerState::Playing, 0)));
        tracker.accept(message(generation, progress(12)));

        tracker.page_reset();
        assert_eq!(tracker.command(None), Err(SessionError::NotReady));
        assert_eq!(
            tracker.restore_command(),
            Some(HostCommand::Load {
                video: VideoId::parse("M7lc1UVf-VE").unwrap(),
                start: Duration::from_secs(12)
            })
        );

        tracker.accept(message(Generation::default(), PageEvent::Ready));
        tracker.command(Some(false)).unwrap();
        assert!(matches!(
            tracker.restore_command(),
            Some(HostCommand::Cue { .. })
        ));
        assert_eq!(tracker.generation(), generation);
    }

    #[test]
    fn ended_and_errors_clear_the_play_intent() {
        let mut tracker = ready_tracker();
        let (generation, _) = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        tracker.accept(message(generation, state(PlayerState::Ended, 600)));
        assert!(matches!(
            tracker.restore_command(),
            Some(HostCommand::Cue { .. })
        ));

        let (generation, _) = tracker
            .begin(item("abc_DEF-123"), Duration::ZERO, true)
            .unwrap();
        assert_eq!(
            tracker.accept(message(
                generation,
                PageEvent::Error(PlayerError::EmbeddingNotAllowed)
            )),
            Some(SessionEvent::Error {
                generation,
                error: PlayerError::EmbeddingNotAllowed
            })
        );
        assert!(matches!(
            tracker.restore_command(),
            Some(HostCommand::Cue { .. })
        ));
    }

    #[test]
    fn a_terminal_error_stops_commands_and_events() {
        let mut tracker = ready_tracker();
        let (generation, _) = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        let error = TerminalError::RecoveryExhausted(BackendFailure::BrowserExited);
        assert_eq!(tracker.fail(error), SessionEvent::Terminal(error));
        assert_eq!(tracker.command(None), Err(SessionError::Terminal(error)));
        assert_eq!(
            tracker
                .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
                .unwrap_err(),
            SessionError::Terminal(error)
        );
        assert_eq!(
            tracker.accept(message(generation, state(PlayerState::Playing, 1))),
            None
        );
        assert_eq!(
            tracker.accept(message(Generation::default(), PageEvent::Ready)),
            None
        );
    }
}
