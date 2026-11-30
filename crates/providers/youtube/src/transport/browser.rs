//! The YouTube Music browser: one app-owned WebView2 profile used for the session check, sign-in,
//! disconnect and the visible player.
//!
//! All WebView2 work runs on one thread that owns its windows and message loop, so GPUI's thread
//! never pumps WebView2's messages. The thread runs one WebView at a time: WebView2 needs the
//! profile's browser process to exit before the profile is opened with other options or
//! deleted, so sign-in, a session check and disconnect first close the player.
//!
//! [`YouTubeMusicBrowser`] blocks; call it off the UI thread. [`RemotePlaybackSession`] is the
//! player as a [`ProviderPlaybackSession`]. On other platforms every call reports that the
//! WebView2 Runtime is unavailable.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use parabolica_domain::provider::{ProviderItemRef, UnavailableReason};
use parabolica_provider_contracts::auth::AuthAttempt;
use parabolica_provider_contracts::auth::profile::ProfileState;
use parabolica_provider_contracts::error::ProviderError;
use parabolica_provider_contracts::service::{AccountIdentity, ServiceId};

use crate::playback::{
    Generation, ProviderPlaybackSession, SessionError, SessionEvent, TerminalError,
};

/// The app ID Windows knows Parabolica by, which is also the player's embedder identity.
pub const APP_ID: &str = "Parabolica.Desktop";

/// The YouTube Music profile inside the per-user app data folder: on Windows
/// `%LOCALAPPDATA%\Parabolica\WebView2\youtube-music`.
pub fn profile_path(app_data: &Path) -> PathBuf {
    app_data.join("WebView2").join("youtube-music")
}

pub(crate) fn runtime_unavailable() -> ProviderError {
    ProviderError::unavailable(
        ServiceId::YOUTUBE_MUSIC,
        UnavailableReason::Blocked("the Microsoft Edge WebView2 Runtime is not available".into()),
    )
}

#[derive(Debug)]
#[cfg_attr(
    not(windows),
    expect(dead_code, reason = "only the Windows browser thread reads requests")
)]
pub(crate) enum Request {
    Inspect(Sender<Result<ProfileState, ProviderError>>),
    SignIn(AuthAttempt, Sender<Result<AccountIdentity, ProviderError>>),
    Clear(Sender<Result<(), ProviderError>>),
    Player(PlayerRequest, Sender<Result<Generation, SessionError>>),
    Shutdown(Sender<()>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PlayerRequest {
    Load(ProviderItemRef, Duration),
    Cue(ProviderItemRef, Duration),
    Play,
    Pause,
    Seek(Duration),
    Stop,
    Close,
}

/// A handle to the browser thread. Clones share the thread.
#[derive(Debug, Clone)]
pub struct YouTubeMusicBrowser {
    requests: Sender<Request>,
}

impl YouTubeMusicBrowser {
    /// Starts the browser thread for the profile at `profile`. No WebView exists until the first
    /// call needs one.
    pub fn start(profile: PathBuf) -> (Self, RemotePlaybackSession) {
        let (requests, receiver) = mpsc::channel();
        let (events, player_events) = mpsc::channel();
        spawn(profile, receiver, events);
        let player = RemotePlaybackSession {
            requests: requests.clone(),
            events: player_events,
            item: None,
        };
        (Self { requests }, player)
    }

    fn call<T>(
        &self,
        request: impl FnOnce(Sender<Result<T, ProviderError>>) -> Request,
    ) -> Result<T, ProviderError> {
        let (reply, result) = mpsc::channel();
        self.requests
            .send(request(reply))
            .map_err(|_| runtime_unavailable())?;
        result.recv().map_err(|_| runtime_unavailable())?
    }

    /// Loads YouTube Music in a hidden, muted WebView and reports the session it shows.
    pub fn inspect(&self) -> Result<ProfileState, ProviderError> {
        self.call(Request::Inspect)
    }

    /// Shows YouTube Music in a visible window until its page reports a signed-in account, the
    /// user closes the window or `attempt` is cancelled.
    pub fn sign_in(&self, attempt: &AuthAttempt) -> Result<AccountIdentity, ProviderError> {
        self.call(|reply| Request::SignIn(attempt.clone(), reply))
    }

    /// Closes the player, clears the profile's browsing data, checks that a fresh load is signed
    /// out, waits for the browser to exit and deletes the profile folder.
    pub fn clear(&self) -> Result<(), ProviderError> {
        self.call(Request::Clear)
    }

    /// Closes any window and stops the thread. Blocks until the browser has exited.
    pub fn shutdown(&self) {
        let (reply, done) = mpsc::channel();
        if self.requests.send(Request::Shutdown(reply)).is_ok() {
            let _ = done.recv();
        }
    }
}

/// The visible player as a [`ProviderPlaybackSession`]. Commands wait for the browser thread, so
/// call them off the UI thread. The first load opens the player window.
#[derive(Debug)]
pub struct RemotePlaybackSession {
    requests: Sender<Request>,
    events: Receiver<SessionEvent>,
    item: Option<ProviderItemRef>,
}

impl RemotePlaybackSession {
    fn call(&self, request: PlayerRequest) -> Result<Generation, SessionError> {
        let (reply, result) = mpsc::channel();
        let unavailable = SessionError::Terminal(TerminalError::RuntimeUnavailable);
        self.requests
            .send(Request::Player(request, reply))
            .map_err(|_| unavailable)?;
        result.recv().map_err(|_| unavailable)?
    }

    /// Closes the player window. The session reports [`SessionEvent::Closed`].
    pub fn close(&mut self) -> Result<(), SessionError> {
        self.call(PlayerRequest::Close)?;
        self.item = None;
        Ok(())
    }

    fn start(
        &mut self,
        request: PlayerRequest,
        item: ProviderItemRef,
    ) -> Result<Generation, SessionError> {
        let generation = self.call(request)?;
        self.item = Some(item);
        Ok(generation)
    }
}

impl ProviderPlaybackSession for RemotePlaybackSession {
    fn item(&self) -> Option<&ProviderItemRef> {
        self.item.as_ref()
    }

    fn load(&mut self, item: ProviderItemRef, start: Duration) -> Result<Generation, SessionError> {
        self.start(PlayerRequest::Load(item.clone(), start), item)
    }

    fn cue(&mut self, item: ProviderItemRef, start: Duration) -> Result<Generation, SessionError> {
        self.start(PlayerRequest::Cue(item.clone(), start), item)
    }

    fn play(&mut self) -> Result<(), SessionError> {
        self.call(PlayerRequest::Play).map(drop)
    }

    fn pause(&mut self) -> Result<(), SessionError> {
        self.call(PlayerRequest::Pause).map(drop)
    }

    fn seek(&mut self, position: Duration) -> Result<(), SessionError> {
        self.call(PlayerRequest::Seek(position)).map(drop)
    }

    fn stop(&mut self) -> Result<(), SessionError> {
        self.call(PlayerRequest::Stop).map(drop)
    }

    fn poll_event(&mut self) -> Option<SessionEvent> {
        let event = self.events.try_recv().ok()?;
        if event == SessionEvent::Closed {
            self.item = None;
        }
        Some(event)
    }
}

#[cfg(windows)]
fn spawn(profile: PathBuf, requests: Receiver<Request>, events: Sender<SessionEvent>) {
    super::webview2::spawn_browser_thread(profile, requests, events);
}

/// No WebView2 here: dropping the receiver makes every call fail as unavailable.
#[cfg(not(windows))]
fn spawn(_: PathBuf, requests: Receiver<Request>, _: Sender<SessionEvent>) {
    drop(requests);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_lives_under_the_app_data_folder() {
        let app_data = Path::new("app-data").join("Parabolica");
        assert_eq!(
            profile_path(&app_data),
            app_data.join("WebView2").join("youtube-music")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn without_webview2_every_call_is_unavailable() {
        use parabolica_domain::provider::{ProviderId, ProviderItemId};

        let (browser, mut player) = YouTubeMusicBrowser::start(PathBuf::from("unused"));
        assert_eq!(browser.inspect(), Err(runtime_unavailable()));
        assert_eq!(browser.clear(), Err(runtime_unavailable()));
        let item = ProviderItemRef {
            provider: ProviderId::YouTubeMusic,
            item: ProviderItemId("M7lc1UVf-VE".to_owned()),
        };
        assert_eq!(
            player.load(item, Duration::ZERO),
            Err(SessionError::Terminal(TerminalError::RuntimeUnavailable))
        );
        assert_eq!(player.item(), None);
        browser.shutdown();
    }
}
