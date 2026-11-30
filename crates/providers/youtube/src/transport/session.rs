//! Platform-independent session state for a browser-hosted player: the current item and
//! generation, readiness, and which page events still apply.

use std::time::Duration;

use parabolica_domain::provider::{ProviderId, ProviderItemRef};

use super::protocol::{HostCommand, HostMessage, PageEvent, PageMessage, VideoId};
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
    /// Whether recovery restores the item playing or cued. Native commands set it, and so do
    /// playing, paused and ended states the page reports after handling the latest of them.
    wants_playing: bool,
    /// The sequence of the last command posted.
    sequence: u64,
    /// The sequence of the last command that set `wants_playing`. A state the page reported
    /// before handling it is older than that intent and does not change it.
    intent: u64,
    /// The sequence of the last seek posted. A position the page reported before handling it is
    /// older than the seek target and does not replace it. The page reports no position after a
    /// seek while paused, so the target is what recovery restores.
    seek: u64,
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
    /// A tracker whose first item gets the generation after `previous`, so events from a session
    /// it replaces never match its items.
    pub fn after(previous: Generation) -> Self {
        Self {
            generation: previous,
            ..Self::default()
        }
    }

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

    fn stamp(&mut self, command: HostCommand) -> HostMessage {
        self.sequence += 1;
        HostMessage {
            generation: self.generation,
            sequence: self.sequence,
            command,
        }
    }

    /// Starts a new generation for `item` and returns the message that loads it.
    pub fn begin(
        &mut self,
        item: ProviderItemRef,
        start: Duration,
        play: bool,
    ) -> Result<HostMessage, SessionError> {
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
        let message = self.stamp(command);
        self.intent = message.sequence;
        Ok(message)
    }

    /// Stamps a transport command for the current generation. `playing` records the caller's
    /// intent so recovery restores it; `None` leaves it unchanged.
    pub fn command(
        &mut self,
        command: HostCommand,
        playing: Option<bool>,
    ) -> Result<HostMessage, SessionError> {
        if let Some(error) = self.terminal {
            return Err(SessionError::Terminal(error));
        }
        if self.current.is_none() {
            return Err(SessionError::NoItem);
        }
        if !self.ready {
            return Err(SessionError::NotReady);
        }
        let message = self.stamp(command);
        if let Some(playing) = playing {
            self.wants_playing = playing;
            self.intent = message.sequence;
        }
        if let HostCommand::Seek(position) = message.command {
            self.position = position;
            self.seek = message.sequence;
        }
        Ok(message)
    }

    /// Pauses a player that is no longer displayed. While the page loads or recovers it cannot
    /// take the pause, so the item it restores at `Ready` is cued instead, and returns `None`.
    pub fn pause_hidden(&mut self) -> Result<Option<HostMessage>, SessionError> {
        match self.command(HostCommand::Pause, Some(false)) {
            Err(SessionError::NotReady) => {
                self.wants_playing = false;
                // The restore is the next command posted, and it carries this intent.
                self.intent = self.sequence + 1;
                Ok(None)
            }
            result => result.map(Some),
        }
    }

    /// The page was reloaded or recreated: it is not ready and has forgotten the item.
    pub fn page_reset(&mut self) {
        self.ready = false;
    }

    /// The message that restores the current item after a page reset, at its last position and
    /// with the current play/pause intent. The generation is unchanged.
    pub fn restore(&mut self) -> Option<HostMessage> {
        let current = self.current.as_ref()?;
        let video = current.video.clone();
        let start = self.position;
        let command = if self.wants_playing {
            HostCommand::Load { video, start }
        } else {
            HostCommand::Cue { video, start }
        };
        Some(self.stamp(command))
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
                if message.handled >= self.seek {
                    self.position = position;
                }
                // States reported after the page handled the latest intent include the user's
                // own use of the player's controls.
                if message.handled >= self.intent {
                    match state {
                        PlayerState::Playing => self.wants_playing = true,
                        PlayerState::Paused | PlayerState::Ended => self.wants_playing = false,
                        PlayerState::Unstarted | PlayerState::Buffering | PlayerState::Cued => {}
                    }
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
                if message.handled >= self.seek {
                    self.position = position;
                }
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

    /// A page message sent after the page handled the command with sequence `handled`.
    fn message(generation: Generation, handled: u64, event: PageEvent) -> PageMessage {
        PageMessage {
            generation,
            handled,
            event,
        }
    }

    /// A page message for the current generation, sent after the page handled every command.
    fn reply(tracker: &SessionTracker, event: PageEvent) -> PageMessage {
        message(tracker.generation, tracker.sequence, event)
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
            tracker.accept(message(Generation::default(), 0, PageEvent::Ready)),
            Some(SessionEvent::Ready)
        );
        tracker
    }

    /// Simulates a renderer crash and returns the command recovery posts.
    fn recover(tracker: &mut SessionTracker) -> HostCommand {
        tracker.page_reset();
        tracker.restore().expect("an item to restore").command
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
        let first = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        assert!(matches!(first.command, HostCommand::Load { .. }));
        let second = tracker
            .begin(item("abc_DEF-123"), Duration::from_secs(5), false)
            .unwrap();
        assert!(matches!(second.command, HostCommand::Cue { .. }));
        assert!(second.generation > first.generation);
        assert!(second.sequence > first.sequence);

        let (first, second) = (first.generation, second.generation);
        assert_eq!(
            tracker.accept(message(first, 9, state(PlayerState::Playing, 3))),
            None
        );
        assert_eq!(tracker.accept(message(first, 9, progress(4))), None);
        assert_eq!(tracker.state(), None);
        assert_eq!(tracker.position(), Duration::from_secs(5));

        assert!(matches!(
            tracker.accept(message(second, 9, state(PlayerState::Cued, 5))),
            Some(SessionEvent::State {
                state: PlayerState::Cued,
                ..
            })
        ));
    }

    #[test]
    fn a_tracker_after_a_replaced_session_continues_its_generations() {
        let previous = Generation::new(4);
        let mut tracker = SessionTracker::after(previous);
        let message = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        assert_eq!(message.generation, previous.next());
    }

    #[test]
    fn progress_applies_only_while_playing() {
        let mut tracker = ready_tracker();
        tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        assert_eq!(tracker.accept(reply(&tracker, progress(1))), None);

        tracker.accept(reply(&tracker, state(PlayerState::Playing, 0)));
        assert!(matches!(
            tracker.accept(reply(&tracker, progress(2))),
            Some(SessionEvent::Progress { .. })
        ));
        assert_eq!(tracker.position(), Duration::from_secs(2));

        tracker.accept(reply(&tracker, state(PlayerState::Paused, 2)));
        assert_eq!(tracker.accept(reply(&tracker, progress(3))), None);
        assert_eq!(tracker.position(), Duration::from_secs(2));
    }

    #[test]
    fn commands_need_an_item_and_a_ready_page() {
        let mut tracker = SessionTracker::default();
        assert_eq!(
            tracker.command(HostCommand::Play, None),
            Err(SessionError::NoItem)
        );
        let loaded = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        assert_eq!(
            tracker.command(HostCommand::Play, None),
            Err(SessionError::NotReady)
        );
        tracker.accept(message(Generation::default(), 0, PageEvent::Ready));
        let pause = tracker.command(HostCommand::Pause, Some(false)).unwrap();
        assert_eq!(pause.generation, loaded.generation);
        assert_eq!(pause.sequence, loaded.sequence + 1);
    }

    #[test]
    fn restores_the_item_at_its_last_position_and_intent_after_a_reset() {
        let mut tracker = ready_tracker();
        let generation = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap()
            .generation;
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 0)));
        tracker.accept(reply(&tracker, progress(12)));

        tracker.page_reset();
        assert_eq!(
            tracker.command(HostCommand::Play, None),
            Err(SessionError::NotReady)
        );
        let restore = tracker.restore().unwrap();
        assert_eq!(
            restore.command,
            HostCommand::Load {
                video: VideoId::parse("M7lc1UVf-VE").unwrap(),
                start: Duration::from_secs(12)
            }
        );
        assert_eq!(restore.generation, generation);

        tracker.accept(message(Generation::default(), 0, PageEvent::Ready));
        tracker.command(HostCommand::Pause, Some(false)).unwrap();
        assert!(matches!(recover(&mut tracker), HostCommand::Cue { .. }));
        assert_eq!(tracker.generation(), generation);
    }

    #[test]
    fn pausing_inside_the_player_keeps_recovery_paused() {
        let mut tracker = ready_tracker();
        tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 0)));
        // The user pauses with YouTube's own controls; no native command was sent.
        tracker.accept(reply(&tracker, state(PlayerState::Paused, 30)));

        assert_eq!(
            recover(&mut tracker),
            HostCommand::Cue {
                video: VideoId::parse("M7lc1UVf-VE").unwrap(),
                start: Duration::from_secs(30)
            }
        );
    }

    #[test]
    fn playing_inside_the_player_makes_recovery_resume() {
        let mut tracker = ready_tracker();
        tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, false)
            .unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Cued, 0)));
        // The user starts the cued video with YouTube's own controls.
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 0)));
        assert!(matches!(recover(&mut tracker), HostCommand::Load { .. }));

        // The same holds after a native pause the user then overrides inside the player.
        tracker.accept(message(Generation::default(), 0, PageEvent::Ready));
        tracker.command(HostCommand::Pause, Some(false)).unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Paused, 4)));
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 4)));
        assert!(matches!(recover(&mut tracker), HostCommand::Load { .. }));
    }

    #[test]
    fn a_state_sent_before_a_newer_native_command_keeps_that_command_s_intent() {
        let mut tracker = ready_tracker();
        let loaded = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 0)));

        // The page reports a pause made inside the player while a native Play is in flight.
        tracker.command(HostCommand::Play, Some(true)).unwrap();
        let stale = tracker.accept(message(
            loaded.generation,
            loaded.sequence,
            state(PlayerState::Paused, 5),
        ));
        assert!(stale.is_some(), "the state is still shown");
        assert_eq!(tracker.state(), Some(PlayerState::Paused));
        assert!(matches!(recover(&mut tracker), HostCommand::Load { .. }));

        // And the reverse: a playing state from before a native Pause.
        tracker.accept(message(Generation::default(), 0, PageEvent::Ready));
        let before_pause = tracker.sequence;
        tracker.command(HostCommand::Pause, Some(false)).unwrap();
        tracker.accept(message(
            loaded.generation,
            before_pause,
            state(PlayerState::Playing, 6),
        ));
        assert!(matches!(recover(&mut tracker), HostCommand::Cue { .. }));
    }

    #[test]
    fn a_seek_does_not_hide_the_states_that_follow_it() {
        let mut tracker = ready_tracker();
        tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, false)
            .unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Cued, 0)));
        // Seeking a cued video starts it.
        tracker
            .command(HostCommand::Seek(Duration::from_secs(40)), None)
            .unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 40)));
        assert!(matches!(recover(&mut tracker), HostCommand::Load { .. }));
    }

    #[test]
    fn recovery_restores_a_seek_made_while_paused() {
        let mut tracker = ready_tracker();
        tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 0)));
        tracker.accept(reply(&tracker, progress(10)));
        tracker.command(HostCommand::Pause, Some(false)).unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Paused, 10)));

        // A paused player reports neither a state nor progress after seeking.
        tracker
            .command(HostCommand::Seek(Duration::from_secs(90)), None)
            .unwrap();
        assert_eq!(tracker.position(), Duration::from_secs(90));
        assert_eq!(
            recover(&mut tracker),
            HostCommand::Cue {
                video: VideoId::parse("M7lc1UVf-VE").unwrap(),
                start: Duration::from_secs(90)
            }
        );
    }

    #[test]
    fn positions_reported_before_a_seek_do_not_replace_its_target() {
        let mut tracker = ready_tracker();
        let loaded = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 0)));
        tracker
            .command(HostCommand::Seek(Duration::from_secs(90)), None)
            .unwrap();

        // Progress and a state the page sent before it handled the seek.
        let stale = tracker.accept(message(loaded.generation, loaded.sequence, progress(11)));
        assert!(stale.is_some(), "the progress is still shown");
        tracker.accept(message(
            loaded.generation,
            loaded.sequence,
            state(PlayerState::Buffering, 11),
        ));
        assert_eq!(tracker.state(), Some(PlayerState::Buffering));
        assert_eq!(tracker.position(), Duration::from_secs(90));

        // Positions after the seek apply.
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 90)));
        tracker.accept(reply(&tracker, progress(92)));
        assert_eq!(tracker.position(), Duration::from_secs(92));
        assert_eq!(
            recover(&mut tracker),
            HostCommand::Load {
                video: VideoId::parse("M7lc1UVf-VE").unwrap(),
                start: Duration::from_secs(92)
            }
        );
    }

    #[test]
    fn hiding_the_player_before_its_first_ready_cues_the_item() {
        let mut tracker = SessionTracker::default();
        tracker
            .begin(item("M7lc1UVf-VE"), Duration::from_secs(7), true)
            .unwrap();
        assert_eq!(tracker.pause_hidden(), Ok(None));

        assert_eq!(
            tracker.accept(message(Generation::default(), 0, PageEvent::Ready)),
            Some(SessionEvent::Ready)
        );
        assert_eq!(
            tracker.restore().unwrap().command,
            HostCommand::Cue {
                video: VideoId::parse("M7lc1UVf-VE").unwrap(),
                start: Duration::from_secs(7)
            }
        );
    }

    #[test]
    fn hiding_the_player_during_recovery_cues_the_item() {
        let mut tracker = ready_tracker();
        let loaded = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 0)));
        tracker.accept(reply(&tracker, progress(20)));

        tracker.page_reset();
        assert_eq!(tracker.pause_hidden(), Ok(None));
        // A playing state the crashed page sent before the reset does not undo the pause.
        tracker.accept(message(
            loaded.generation,
            loaded.sequence,
            state(PlayerState::Playing, 21),
        ));
        tracker.accept(message(Generation::default(), 0, PageEvent::Ready));
        let restore = tracker.restore().unwrap();
        assert_eq!(
            restore.command,
            HostCommand::Cue {
                video: VideoId::parse("M7lc1UVf-VE").unwrap(),
                start: Duration::from_secs(21)
            }
        );

        // The user starts the cued item inside the restored player.
        tracker.accept(reply(&tracker, state(PlayerState::Playing, 21)));
        assert!(matches!(recover(&mut tracker), HostCommand::Load { .. }));
    }

    #[test]
    fn hiding_a_ready_player_pauses_it() {
        let mut tracker = ready_tracker();
        tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        let pause = tracker.pause_hidden().unwrap().expect("a pause to post");
        assert_eq!(pause.command, HostCommand::Pause);
        assert!(matches!(recover(&mut tracker), HostCommand::Cue { .. }));
    }

    #[test]
    fn ended_and_errors_clear_the_play_intent() {
        let mut tracker = ready_tracker();
        tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap();
        tracker.accept(reply(&tracker, state(PlayerState::Ended, 600)));
        assert!(matches!(recover(&mut tracker), HostCommand::Cue { .. }));

        tracker.accept(message(Generation::default(), 0, PageEvent::Ready));
        let generation = tracker
            .begin(item("abc_DEF-123"), Duration::ZERO, true)
            .unwrap()
            .generation;
        assert_eq!(
            tracker.accept(reply(
                &tracker,
                PageEvent::Error(PlayerError::EmbeddingNotAllowed)
            )),
            Some(SessionEvent::Error {
                generation,
                error: PlayerError::EmbeddingNotAllowed
            })
        );
        assert!(matches!(recover(&mut tracker), HostCommand::Cue { .. }));
    }

    #[test]
    fn a_terminal_error_stops_commands_and_events() {
        let mut tracker = ready_tracker();
        let generation = tracker
            .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
            .unwrap()
            .generation;
        let error = TerminalError::RecoveryExhausted(BackendFailure::BrowserExited);
        assert_eq!(tracker.fail(error), SessionEvent::Terminal(error));
        assert_eq!(
            tracker.command(HostCommand::Play, None),
            Err(SessionError::Terminal(error))
        );
        assert_eq!(
            tracker
                .begin(item("M7lc1UVf-VE"), Duration::ZERO, true)
                .unwrap_err(),
            SessionError::Terminal(error)
        );
        assert_eq!(
            tracker.accept(message(generation, 9, state(PlayerState::Playing, 1))),
            None
        );
        assert_eq!(
            tracker.accept(message(Generation::default(), 0, PageEvent::Ready)),
            None
        );
    }
}
