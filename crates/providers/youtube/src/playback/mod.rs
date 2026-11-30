//! Provider-managed playback through the visible YouTube player.
//!
//! [`ProviderPlaybackSession`] is the contract the provider playback controller (#17) drives. It
//! exposes the item identity, transport commands and generation-tagged events only: no cookies,
//! media URLs, script evaluation or navigation.
//!
//! [`support`] is the capability matrix observed for this route. The browser decodes and outputs
//! the audio, so [`route`] is always provider-managed and the app cannot apply ReplayGain, choose
//! the output device or inspect the stream format.

use std::time::Duration;

use parabolica_domain::format::DeliveryFormat;
use parabolica_domain::output::PlaybackRoute;
use parabolica_domain::provider::{Capability, ProviderId, ProviderItemRef};
use parabolica_provider_contracts::capabilities::{Access, ProviderSupport};

/// How the app describes this route's output stage.
pub const OUTPUT_OWNER: &str = "Managed by YouTube Music/browser";

/// The capabilities the visible player was observed to provide. Playback and seek work for
/// public, embeddable items without an account; a signed-in profile plays as that account.
///
/// Not declared, so `NotSupported`: `AppOwnedPcm` (the browser owns decoding and output), so
/// native ReplayGain, output-device, exclusive and ASIO selection do not apply; `Gapless`;
/// `BackgroundPlayback` (the player must stay displayed); `QualityInspection` (the IFrame API
/// exposes no audio codec, bitrate, sample rate or channel count); and catalog, playlists, likes,
/// radio and lyrics until #16, #18 and #29 implement them.
pub fn support() -> ProviderSupport {
    ProviderSupport::new(ProviderId::YouTubeMusic)
        .declare(Capability::Playback, Access::Public)
        .declare(Capability::Seek, Access::Public)
}

/// The player reports no delivery format, so every field is unknown.
pub fn delivery() -> DeliveryFormat {
    DeliveryFormat::default()
}

/// The route of an item played through the visible player.
pub fn route(item: ProviderItemRef) -> PlaybackRoute {
    PlaybackRoute::ProviderManaged {
        item,
        delivery: delivery(),
    }
}

/// Identifies one loaded item. Every load or cue starts a new generation, and events carry the
/// generation they belong to, so a late event from the previous item is never applied to the
/// next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Generation(u64);

impl Generation {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// The player's own state, as the IFrame API reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlayerState {
    Unstarted,
    Cued,
    Buffering,
    Playing,
    Paused,
    Ended,
}

/// An error the player reported for the current item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlayerError {
    /// Error 2: the request had an invalid parameter.
    InvalidRequest,
    /// Error 5: the HTML5 player could not play the item.
    PlayerFailure,
    /// Error 100: removed or private.
    NotFound,
    /// Errors 101 and 150: the owner does not allow embedded playback.
    EmbeddingNotAllowed,
    /// Error 153: the request carried no `Referer` or equivalent embedder identity.
    MissingEmbedderIdentity,
    Other(i64),
}

impl PlayerError {
    pub fn from_code(code: i64) -> Self {
        match code {
            2 => Self::InvalidRequest,
            5 => Self::PlayerFailure,
            100 => Self::NotFound,
            101 | 150 => Self::EmbeddingNotAllowed,
            153 => Self::MissingEmbedderIdentity,
            other => Self::Other(other),
        }
    }
}

/// Why the browser-hosted player stopped working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendFailure {
    /// The browser process exited; the WebView must be recreated.
    BrowserExited,
    /// The player page's renderer exited.
    PageExited,
    /// The player page stopped responding.
    PageUnresponsive,
    /// The renderer of the YouTube player frame exited.
    PlayerFrameExited,
    /// The player page did not load.
    PageLoadFailed,
    /// The YouTube IFrame API script did not load, usually because the network is unavailable.
    ApiUnavailable,
    /// The embedded player did not become ready in time, for example because its frame was
    /// blocked or the network dropped after the API script loaded.
    ReadyTimeout,
}

/// A failure the session cannot recover from. Commands fail with it until the session is
/// replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TerminalError {
    /// The WebView2 Runtime is not installed or could not start.
    RuntimeUnavailable,
    /// The same kind of failure kept recurring.
    RecoveryExhausted(BackendFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("the item is not a YouTube video")]
    UnsupportedItem,
    #[error("no item is loaded")]
    NoItem,
    #[error("the player is not ready")]
    NotReady,
    #[error("the player stopped: {0:?}")]
    Terminal(TerminalError),
    #[error("the player host rejected the command")]
    Host,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// The player page accepts commands. After recovery the session restores the item itself.
    Ready,
    State {
        generation: Generation,
        state: PlayerState,
        position: Duration,
        duration: Duration,
    },
    Progress {
        generation: Generation,
        position: Duration,
        duration: Duration,
    },
    Error {
        generation: Generation,
        error: PlayerError,
    },
    /// The backend failed and the session is restoring the player.
    Recovering(BackendFailure),
    Terminal(TerminalError),
    /// The player was closed, by the user, because its profile is needed for sign-in, a session
    /// check or disconnect, or because a load replaced a player that stopped. `generation` is the
    /// last one the closed player started. The item is unloaded; a new load opens the player
    /// again with later generations.
    Closed {
        generation: Generation,
    },
}

impl SessionEvent {
    /// The generation the event belongs to, if it belongs to one.
    pub fn generation(&self) -> Option<Generation> {
        match self {
            Self::State { generation, .. }
            | Self::Progress { generation, .. }
            | Self::Error { generation, .. }
            | Self::Closed { generation } => Some(*generation),
            Self::Ready | Self::Recovering(_) | Self::Terminal(_) => None,
        }
    }
}

/// Transport control of one provider-owned player.
pub trait ProviderPlaybackSession {
    /// The item the current generation belongs to.
    fn item(&self) -> Option<&ProviderItemRef>;
    /// Loads `item` and starts playback from `start`.
    fn load(&mut self, item: ProviderItemRef, start: Duration) -> Result<Generation, SessionError>;
    /// Loads `item` paused at `start`.
    fn cue(&mut self, item: ProviderItemRef, start: Duration) -> Result<Generation, SessionError>;
    fn play(&mut self) -> Result<(), SessionError>;
    fn pause(&mut self) -> Result<(), SessionError>;
    fn seek(&mut self, position: Duration) -> Result<(), SessionError>;
    fn stop(&mut self) -> Result<(), SessionError>;
    /// The next event, if one is pending. Call it from the thread that owns the session.
    fn poll_event(&mut self) -> Option<SessionEvent>;
}

#[cfg(test)]
mod tests {
    use parabolica_domain::provider::{Availability, ProviderItemId, UnavailableReason};
    use parabolica_domain::signal_path::{ProcessingState, SignalPath, StageStatus};
    use parabolica_provider_contracts::account::Connection;
    use parabolica_provider_contracts::capabilities::Reachability;

    use super::*;

    #[test]
    fn only_playback_and_seek_are_declared() {
        let capabilities = support().capabilities(&Connection::SignedOut, &Reachability::Online);
        assert!(capabilities.is_available(Capability::Playback));
        assert!(capabilities.is_available(Capability::Seek));
        for capability in [
            Capability::AppOwnedPcm,
            Capability::Gapless,
            Capability::BackgroundPlayback,
            Capability::QualityInspection,
            Capability::Search,
            Capability::LibraryRead,
            Capability::PlaylistRead,
            Capability::PlaylistWrite,
            Capability::Likes,
            Capability::Radio,
            Capability::Lyrics,
        ] {
            assert_eq!(
                capabilities.availability(capability),
                Availability::Unavailable(UnavailableReason::NotSupported),
                "{capability:?}"
            );
        }
        assert_eq!(
            capabilities.playback_owner(),
            parabolica_domain::provider::PlaybackOwner::Provider(ProviderId::YouTubeMusic)
        );
    }

    #[test]
    fn offline_playback_is_unavailable() {
        let capabilities = support().capabilities(&Connection::SignedOut, &Reachability::Offline);
        assert_eq!(
            capabilities.availability(Capability::Playback),
            Availability::Unavailable(UnavailableReason::Offline)
        );
    }

    #[test]
    fn the_route_is_provider_managed_with_no_reported_format() {
        let item = ProviderItemRef {
            provider: ProviderId::YouTubeMusic,
            item: ProviderItemId("M7lc1UVf-VE".to_owned()),
        };
        let route = route(item);
        assert!(!route.native_controls_apply());
        let PlaybackRoute::ProviderManaged { delivery, .. } = &route else {
            panic!("expected a provider-managed route");
        };
        assert_eq!(delivery, &DeliveryFormat::default());
        let path = SignalPath::describe(&route, None, &ProcessingState::TRANSPARENT);
        assert!(
            path.stages
                .iter()
                .any(|stage| stage.status == StageStatus::ManagedBy(ProviderId::YouTubeMusic))
        );
    }
}
