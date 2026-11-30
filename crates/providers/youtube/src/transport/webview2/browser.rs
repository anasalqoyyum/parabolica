//! The thread behind [`YouTubeMusicBrowser`](crate::transport::browser::YouTubeMusicBrowser).
//!
//! It owns every WebView2 object and window it creates and runs their message loop. Requests
//! arrive over a channel and run one at a time. While a session check, sign-in or disconnect
//! runs, player requests are answered at once with `NotReady` and other requests wait.

use std::collections::VecDeque;
use std::num::NonZeroIsize;
use std::path::PathBuf;
use std::sync::Once;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use parabolica_domain::provider::UnavailableReason;
use parabolica_provider_contracts::auth::profile::ProfileState;
use parabolica_provider_contracts::auth::{AuthAttempt, AuthorizationError};
use parabolica_provider_contracts::error::{ProviderError, ProviderErrorKind};
use parabolica_provider_contracts::service::{AccountIdentity, ServiceId};
use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetClientRect,
    GetWindowLongPtrW, IDC_ARROW, IsIconic, LoadCursorW, MINMAXINFO, MsgWaitForMultipleObjects,
    QS_ALLINPUT, RegisterClassW, SW_RESTORE, SW_SHOWNORMAL, SetForegroundWindow, SetWindowLongPtrW,
    ShowWindow, WINDOW_EX_STYLE, WM_CLOSE, WM_GETMINMAXINFO, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{HSTRING, w};

use super::host::{Bounds, HostError, HostEvent, HostOptions, PlayerHost, pump_pending_messages};
use super::profile::ProfileDir;
use super::session::WebView2PlaybackSession;
use crate::playback::{
    Generation, PlayerState, ProviderPlaybackSession, SessionError, SessionEvent, TerminalError,
};
use crate::transport::browser::{APP_ID, PlayerRequest, Request, runtime_unavailable};
use crate::transport::identity::EmbedIdentity;
use crate::transport::navigation::HostContent;
use crate::transport::page_session::{http_restriction, is_music_page, parse_session, protocol};
use crate::transport::recovery::{ProcessFailure, RecoveryPolicy};
use crate::transport::session::video_for;

const SERVICE: ServiceId = ServiceId::YOUTUBE_MUSIC;
const POLL: Duration = Duration::from_millis(15);
const LOAD_TIMEOUT: Duration = Duration::from_secs(45);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const PROFILE_DELETE_TIMEOUT: Duration = Duration::from_secs(5);
const SIGN_IN_TITLE: &str = "Sign in to YouTube Music - Parabolica";
const PLAYER_TITLE: &str = "YouTube Music player - Parabolica";
/// Window sizes at 96 DPI. The player's client area stays above the 200x200 minimum.
const SIGN_IN_SIZE: (i32, i32) = (1040, 780);
const PLAYER_SIZE: (i32, i32) = (720, 470);
const HIDDEN_SIZE: (i32, i32) = (1024, 768);
const MIN_WINDOW_SIZE: (i32, i32) = (320, 300);

pub(crate) fn spawn_browser_thread(
    profile: PathBuf,
    requests: Receiver<Request>,
    events: Sender<SessionEvent>,
) {
    // If the thread cannot start, the receiver is dropped and every call reports the runtime as
    // unavailable.
    let _ = thread::Builder::new()
        .name("youtube-music-browser".to_owned())
        .spawn(move || {
            // SAFETY: initializes COM for this new thread; balanced below.
            let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let identity =
                EmbedIdentity::from_app_id(APP_ID).expect("the app ID is a valid host name");
            Worker {
                profile: ProfileDir::persistent(profile),
                identity,
                requests,
                deferred: VecDeque::new(),
                stopping: false,
                player: None,
                last_generation: Generation::default(),
                events,
            }
            .run();
            if com.is_ok() {
                // SAFETY: balances the successful CoInitializeEx above on the same thread.
                unsafe { CoUninitialize() };
            }
        });
}

struct Worker {
    profile: ProfileDir,
    identity: EmbedIdentity,
    requests: Receiver<Request>,
    /// Requests that arrived while another one ran.
    deferred: VecDeque<Request>,
    /// A shutdown is waiting; the running request ends early.
    stopping: bool,
    player: Option<Player>,
    /// The last generation a closed player started. The next player continues after it, so
    /// the closed player's late events, including its `Closed`, never match the new items.
    last_generation: Generation,
    events: Sender<SessionEvent>,
}

struct Player {
    window: HostWindow,
    session: WebView2PlaybackSession,
    bounds: Bounds,
    minimized: bool,
    /// The session reported a terminal error; the next load replaces it.
    failed: bool,
}

impl Player {
    /// The session, after restoring a minimized window for a command that can start playback:
    /// YouTube does not allow playback from a player that is not displayed.
    fn displayed(&mut self) -> Result<&mut WebView2PlaybackSession, SessionError> {
        if !self.window.show() {
            return Err(SessionError::Host);
        }
        self.minimized = false;
        Ok(&mut self.session)
    }
}

/// A YouTube Music page and the host events it reports.
struct MusicPage {
    host: PlayerHost,
    events: Receiver<HostEvent>,
}

/// A top-level load that completed.
struct Loaded {
    music: bool,
}

impl Worker {
    fn run(&mut self) {
        loop {
            pump_pending_messages();
            loop {
                let request = match self.deferred.pop_front() {
                    Some(request) => request,
                    None => match self.requests.try_recv() {
                        Ok(request) => request,
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            self.close_player();
                            return;
                        }
                    },
                };
                if let Request::Shutdown(reply) = request {
                    self.close_player();
                    let _ = reply.send(());
                    return;
                }
                self.handle(request);
            }
            self.service_player();
            wait_for_messages(POLL);
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Inspect(reply) => {
                let _ = reply.send(self.inspect());
            }
            Request::SignIn(attempt, reply) => {
                let _ = reply.send(self.sign_in(&attempt));
            }
            Request::Clear(reply) => {
                let _ = reply.send(self.clear());
            }
            Request::Player(request, reply) => {
                let _ = reply.send(self.player_request(request));
            }
            Request::Shutdown(_) => unreachable!("handled by run"),
        }
    }

    /// Takes requests that arrive while a long request runs: player requests are refused, the
    /// rest wait their turn.
    fn defer_requests(&mut self) {
        while let Ok(request) = self.requests.try_recv() {
            match request {
                Request::Player(_, reply) => {
                    let _ = reply.send(Err(SessionError::NotReady));
                }
                request => {
                    self.stopping |= matches!(request, Request::Shutdown(_));
                    self.deferred.push_back(request);
                }
            }
        }
    }

    fn open_page(&self, window: &HostWindow, muted: bool) -> Result<MusicPage, ProviderError> {
        let (sender, events) = std::sync::mpsc::channel();
        let options = HostOptions {
            profile: self.profile.clone(),
            identity: self.identity.clone(),
            content: HostContent::YouTubeMusic,
            dev_tools: false,
        };
        let host =
            PlayerHost::create(window, window.bounds(), options, sender).map_err(host_error)?;
        if muted {
            host.set_muted(true).map_err(host_error)?;
        }
        Ok(MusicPage { host, events })
    }

    /// Waits for the next completed top-level load. During sign-in, `attempt` ends the wait when
    /// it is cancelled or the user closes the window, and load failures other than going offline
    /// leave the page to the user.
    fn wait_load(
        &mut self,
        page: &mut MusicPage,
        window: &HostWindow,
        attempt: Option<&AuthAttempt>,
        deadline: Instant,
    ) -> Result<Loaded, ProviderError> {
        let mut bounds = window.bounds();
        loop {
            pump_pending_messages();
            self.defer_requests();
            if let Some(attempt) = attempt {
                if attempt.is_cancelled() || window.close_requested() || self.stopping {
                    return Err(ProviderError::new(SERVICE, ProviderErrorKind::Cancelled));
                }
                let current = window.bounds();
                if current != bounds && page.host.set_bounds(current).is_ok() {
                    bounds = current;
                }
            }
            while let Ok(event) = page.events.try_recv() {
                match event {
                    HostEvent::PageLoaded {
                        location,
                        http_status,
                    } => {
                        if let Some(reason) = http_status.and_then(http_restriction) {
                            return Err(ProviderError::unavailable(SERVICE, reason));
                        }
                        return Ok(Loaded {
                            music: is_music_page(&location),
                        });
                    }
                    HostEvent::NavigationFailed { status, .. } => {
                        let error = navigation_error(status);
                        if attempt.is_none() || is_offline(&error) {
                            return Err(error);
                        }
                    }
                    HostEvent::ProcessFailed(ProcessFailure::BrowserExited) => {
                        return Err(protocol("the WebView2 browser process exited"));
                    }
                    _ => {}
                }
            }
            if Instant::now() >= deadline {
                return Err(match attempt {
                    Some(attempt) => attempt.fail(AuthorizationError::TimedOut),
                    None => protocol("YouTube Music did not finish loading"),
                });
            }
            wait_for_messages(POLL);
        }
    }

    fn read_session(page: &MusicPage, loaded: &Loaded) -> Result<ProfileState, ProviderError> {
        if !loaded.music {
            // A consent or sign-in interstitial only appears to a signed-out visitor.
            return Ok(ProfileState::SignedOut);
        }
        let json = page.host.read_page_session().map_err(host_error)?;
        parse_session(&json)
    }

    fn close_page(page: MusicPage) -> Result<(), ProviderError> {
        page.host.close().map_err(host_error)
    }

    fn inspect(&mut self) -> Result<ProfileState, ProviderError> {
        self.close_player();
        let window = HostWindow::create("", HIDDEN_SIZE, false).map_err(window_error)?;
        let mut page = self.open_page(&window, true)?;
        let state = self
            .wait_load(&mut page, &window, None, Instant::now() + LOAD_TIMEOUT)
            .and_then(|loaded| Self::read_session(&page, &loaded));
        let closed = Self::close_page(page);
        let state = state?;
        closed?;
        Ok(state)
    }

    fn sign_in(&mut self, attempt: &AuthAttempt) -> Result<AccountIdentity, ProviderError> {
        attempt.check()?;
        self.close_player();
        let window = HostWindow::create(SIGN_IN_TITLE, SIGN_IN_SIZE, true).map_err(window_error)?;
        let mut page = self.open_page(&window, false)?;
        let deadline = Instant::now() + SIGN_IN_TIMEOUT;
        let result = loop {
            let loaded = match self.wait_load(&mut page, &window, Some(attempt), deadline) {
                Ok(loaded) => loaded,
                Err(error) => break Err(error),
            };
            if !loaded.music {
                continue;
            }
            match Self::read_session(&page, &loaded) {
                Ok(ProfileState::SignedIn(account)) => break Ok(account),
                // Signed out, or a page still settling: wait for the next load.
                Ok(ProfileState::SignedOut) | Err(_) => {}
            }
        };
        let closed = Self::close_page(page);
        let account = result?;
        closed?;
        Ok(account)
    }

    fn clear(&mut self) -> Result<(), ProviderError> {
        self.close_player();
        let window = HostWindow::create("", HIDDEN_SIZE, false).map_err(window_error)?;
        let mut page = self.open_page(&window, true)?;
        // Let the first load finish so it cannot set cookies after the clear.
        let _ = self.wait_load(&mut page, &window, None, Instant::now() + LOAD_TIMEOUT);
        let verified = page
            .host
            .clear_browsing_data()
            .map_err(host_error)
            .and_then(|()| page.host.reload().map_err(host_error))
            .and_then(|()| {
                match self.wait_load(&mut page, &window, None, Instant::now() + LOAD_TIMEOUT) {
                    Ok(loaded) => match Self::read_session(&page, &loaded)? {
                        ProfileState::SignedOut => Ok(true),
                        ProfileState::SignedIn(_) => Err(protocol(
                            "YouTube Music still reported a sign-in after clearing the profile",
                        )),
                    },
                    // Offline: the clear completed but a fresh load cannot confirm it.
                    Err(error) if is_offline(&error) => Ok(false),
                    Err(error) => Err(error),
                }
            });
        let closed = Self::close_page(page);
        let verified = verified?;
        closed?;
        match self.profile.delete(PROFILE_DELETE_TIMEOUT) {
            Ok(()) => Ok(()),
            Err(_) if verified => Ok(()),
            Err(_) => Err(protocol(
                "the cleared profile could not be checked or removed",
            )),
        }
    }

    fn player_request(&mut self, request: PlayerRequest) -> Result<Generation, SessionError> {
        match request {
            PlayerRequest::Load(item, start) | PlayerRequest::Cue(item, start)
                if video_for(&item).is_err() =>
            {
                let _ = (item, start);
                Err(SessionError::UnsupportedItem)
            }
            PlayerRequest::Load(item, start) => self.open_player()?.displayed()?.load(item, start),
            PlayerRequest::Cue(item, start) => self.open_player()?.session.cue(item, start),
            PlayerRequest::Play => self
                .current_player()?
                .displayed()?
                .play()
                .map(|()| Generation::default()),
            PlayerRequest::Pause => self
                .current_player()?
                .session
                .pause()
                .map(|()| Generation::default()),
            // Seeking a cued video starts it.
            PlayerRequest::Seek(position) => self
                .current_player()?
                .displayed()?
                .seek(position)
                .map(|()| Generation::default()),
            PlayerRequest::Stop => self
                .current_player()?
                .session
                .stop()
                .map(|()| Generation::default()),
            PlayerRequest::Close => {
                self.close_player();
                Ok(Generation::default())
            }
        }
    }

    fn current_player(&mut self) -> Result<&mut Player, SessionError> {
        self.player.as_mut().ok_or(SessionError::NoItem)
    }

    /// The player, opened in its own visible window if needed.
    fn open_player(&mut self) -> Result<&mut Player, SessionError> {
        if self.player.as_ref().is_some_and(|player| player.failed) {
            self.close_player();
        }
        if self.player.is_none() {
            let window = HostWindow::create(PLAYER_TITLE, PLAYER_SIZE, true)
                .map_err(|_| SessionError::Host)?;
            let bounds = window.bounds();
            let options = HostOptions {
                profile: self.profile.clone(),
                identity: self.identity.clone(),
                content: HostContent::Player,
                dev_tools: false,
            };
            let session = WebView2PlaybackSession::create(
                &window,
                bounds,
                options,
                RecoveryPolicy::default(),
            )
            .map_err(|error| match error {
                HostError::RuntimeUnavailable => {
                    SessionError::Terminal(TerminalError::RuntimeUnavailable)
                }
                _ => SessionError::Host,
            })?
            .continuing_after(self.last_generation);
            self.player = Some(Player {
                window,
                session,
                bounds,
                minimized: false,
                failed: false,
            });
        }
        self.current_player()
    }

    /// Forwards player events and applies the window's state. Minimizing pauses: YouTube does not
    /// allow playback from a player that is not displayed. Commands that can start playback
    /// restore the window first.
    fn service_player(&mut self) {
        let Some(player) = &mut self.player else {
            return;
        };
        let mut playing = false;
        while let Some(event) = player.session.poll_event() {
            player.failed |= matches!(event, SessionEvent::Terminal(_));
            playing |= matches!(
                event,
                SessionEvent::State {
                    state: PlayerState::Playing,
                    ..
                }
            );
            let _ = self.events.send(event);
        }
        if player.window.close_requested() {
            self.close_player();
            return;
        }
        let minimized = player.window.is_minimized();
        if minimized && (!player.minimized || playing) {
            let _ = player.session.pause_hidden();
        }
        player.minimized = minimized;
        if !minimized {
            let bounds = player.window.bounds();
            if bounds != player.bounds && player.session.host_mut().set_bounds(bounds).is_ok() {
                player.bounds = bounds;
            }
        }
    }

    /// Closes the player window and waits for its browser to exit, so the profile is free.
    fn close_player(&mut self) {
        if let Some(Player {
            window, session, ..
        }) = self.player.take()
        {
            let generation = session.generation();
            self.last_generation = generation;
            let _ = session.close();
            drop(window);
            let _ = self.events.send(SessionEvent::Closed { generation });
        }
    }
}

fn host_error(error: HostError) -> ProviderError {
    match error {
        HostError::RuntimeUnavailable => runtime_unavailable(),
        error => protocol(&format!("WebView2: {error}")),
    }
}

fn window_error(error: windows::core::Error) -> ProviderError {
    protocol(&format!("the window could not be created: {error}"))
}

fn navigation_error(status: i32) -> ProviderError {
    let status = COREWEBVIEW2_WEB_ERROR_STATUS(status);
    let offline = [
        COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED,
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED,
        COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT,
        COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE,
        COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT,
        COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED,
        COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET,
    ];
    if offline.contains(&status) {
        ProviderError::unavailable(SERVICE, UnavailableReason::Offline)
    } else {
        protocol(&format!(
            "YouTube Music did not load (WebView2 error {})",
            status.0
        ))
    }
}

fn is_offline(error: &ProviderError) -> bool {
    error.kind == ProviderErrorKind::Unavailable(UnavailableReason::Offline)
}

/// Dispatches messages while waiting up to `timeout` for more.
fn wait_for_messages(timeout: Duration) {
    // SAFETY: waits on this thread's message queue only.
    unsafe {
        MsgWaitForMultipleObjects(None, false, timeout.as_millis() as u32, QS_ALLINPUT);
    }
}

/// A top-level window for one WebView. Closing it from the title bar only sets a flag; the
/// worker closes the WebView first and then destroys the window.
struct HostWindow(HWND);

const WINDOW_CLASS: windows::core::PCWSTR = w!("ParabolicaYouTubeMusic");

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CLOSE => {
            // SAFETY: `hwnd` is this class's live window.
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1) };
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let scale = dpi_scale();
            // SAFETY: for WM_GETMINMAXINFO, `lparam` points to a MINMAXINFO Windows owns.
            unsafe {
                (*(lparam.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT {
                    x: scaled(MIN_WINDOW_SIZE.0, scale),
                    y: scaled(MIN_WINDOW_SIZE.1, scale),
                };
            }
            LRESULT(0)
        }
        // SAFETY: forwards the arguments Windows passed in.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn dpi_scale() -> f32 {
    // SAFETY: no arguments.
    (unsafe { GetDpiForSystem() }) as f32 / 96.0
}

fn scaled(value: i32, scale: f32) -> i32 {
    (value as f32 * scale).round() as i32
}

impl HostWindow {
    fn create(title: &str, size: (i32, i32), visible: bool) -> windows::core::Result<Self> {
        static REGISTER: Once = Once::new();
        let scale = dpi_scale();
        // SAFETY: registers this module's window class once and creates a top-level window owned
        // by this thread.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            REGISTER.call_once(|| {
                let class = WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: instance.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                    lpszClassName: WINDOW_CLASS,
                    ..Default::default()
                };
                RegisterClassW(&class);
            });
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                WINDOW_CLASS,
                &HSTRING::from(title),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                scaled(size.0, scale),
                scaled(size.1, scale),
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            if visible {
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(hwnd);
            }
            Ok(Self(hwnd))
        }
    }

    fn close_requested(&self) -> bool {
        // SAFETY: reads this window's user data.
        unsafe { GetWindowLongPtrW(self.0, GWLP_USERDATA) != 0 }
    }

    fn is_minimized(&self) -> bool {
        // SAFETY: IsIconic accepts any window handle.
        unsafe { IsIconic(self.0).as_bool() }
    }

    /// Restores the window if it is minimized. Returns `false` if it stays minimized.
    fn show(&self) -> bool {
        if self.is_minimized() {
            // SAFETY: restores this thread's window.
            let _ = unsafe { ShowWindow(self.0, SW_RESTORE) };
        }
        !self.is_minimized()
    }

    fn bounds(&self) -> Bounds {
        let mut rect = RECT::default();
        // SAFETY: valid window and out-pointer.
        let _ = unsafe { GetClientRect(self.0, &mut rect) };
        Bounds {
            x: 0,
            y: 0,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
        }
    }
}

impl HasWindowHandle for HostWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd = NonZeroIsize::new(self.0.0 as isize).ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::Win32(Win32WindowHandle::new(hwnd));
        // SAFETY: the window lives as long as `self`.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        // SAFETY: destroys the window this thread created.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE;

    use super::*;

    #[test]
    fn a_minimized_player_window_is_restored_before_playback() {
        let window = HostWindow::create("", PLAYER_SIZE, false).expect("create a window");
        assert!(window.show());
        // SAFETY: minimizes the test's own window without activating it.
        let _ = unsafe { ShowWindow(window.0, SW_SHOWMINNOACTIVE) };
        assert!(window.is_minimized());

        assert!(window.show());
        assert!(!window.is_minimized());
    }
}
