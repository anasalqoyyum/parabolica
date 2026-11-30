//! A WebView2 control hosted in a caller-owned window, showing either the player page or a full
//! YouTube Music page.
//!
//! All calls and callbacks run on the thread that created the host, which must run a Win32
//! message loop. Creation and close pump that loop until WebView2 completes them.

use std::cell::Cell;
use std::fmt;
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    BrowserProcessExitedEventHandler, ClearBrowsingDataCompletedHandler,
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, ExecuteScriptCompletedHandler,
    IsDocumentPlayingAudioChangedEventHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler,
    SourceChangedEventHandler, WebMessageReceivedEventHandler, WebResourceRequestedEventHandler,
    take_pwstr,
};
use windows::Win32::Foundation::{E_POINTER, HWND, RECT};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};
use windows::core::{BOOL, HSTRING, Interface as _, PCWSTR, PWSTR};

use super::profile::ProfileDir;
use crate::playback::Generation;
use crate::transport::identity::EmbedIdentity;
use crate::transport::navigation::{HostContent, redacted_location};
use crate::transport::page_session::SESSION_SCRIPT;
use crate::transport::protocol::{HostCommand, PageMessage, parse_page_message};
use crate::transport::recovery::ProcessFailure;

/// The YouTube Player API's minimum embedded size.
pub const MIN_PLAYER_SIZE: i32 = 200;
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
const PROFILE_DELETE_TIMEOUT: Duration = Duration::from_secs(5);
const EMBED_FILTER: &str = "https://www.youtube.com/embed/*";
const PLAYER_BROWSER_ARGUMENTS: &str = "--autoplay-policy=no-user-gesture-required";

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("the Microsoft Edge WebView2 Runtime is not installed")]
    RuntimeUnavailable,
    #[error("the parent window has no Win32 handle")]
    NoWin32Window,
    #[error("the player must be at least {MIN_PLAYER_SIZE}x{MIN_PLAYER_SIZE} pixels")]
    TooSmall,
    #[error("the profile folder could not be prepared or removed: {0}")]
    Profile(#[source] std::io::Error),
    #[error("WebView2 failed: {0}")]
    WebView(#[from] windows::core::Error),
    #[error("WebView2 did not complete the operation")]
    Incomplete,
    #[error("the browser process did not exit within {0:?}")]
    ExitTimeout(Duration),
}

impl From<webview2_com::Error> for HostError {
    fn from(error: webview2_com::Error) -> Self {
        match error {
            webview2_com::Error::WindowsError(error) => Self::WebView(error),
            _ => Self::Incomplete,
        }
    }
}

/// Where the WebView sits in the parent's client area, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Bounds {
    fn rect(self) -> RECT {
        RECT {
            left: self.x,
            top: self.y,
            right: self.x + self.width,
            bottom: self.y + self.height,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostOptions {
    pub profile: ProfileDir,
    pub identity: EmbedIdentity,
    pub content: HostContent,
    pub dev_tools: bool,
}

/// Why a web message was not accepted. The message body is never kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageRejection {
    /// The sender is not the player page, given as a redacted location.
    UntrustedSource(String),
    Invalid(crate::transport::protocol::ProtocolError),
}

#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    Page(PageMessage),
    MessageRejected(MessageRejection),
    /// The top-level page did not load. `status` is a `COREWEBVIEW2_WEB_ERROR_STATUS`.
    NavigationFailed {
        status: i32,
        http_status: Option<i32>,
    },
    /// A top-level page finished loading, with its redacted location.
    PageLoaded {
        location: String,
        http_status: Option<i32>,
    },
    NavigationBlocked {
        location: String,
    },
    /// The page asked for a new window, such as the player's YouTube link. The host does not
    /// open it; the app may show it in the system browser.
    NewWindowBlocked {
        location: String,
    },
    PageChanged {
        location: String,
    },
    /// A request for the embedded player, with the `Referer` WebView2 attached to it.
    EmbedRequested {
        referer: Option<String>,
    },
    ProcessFailed(ProcessFailure),
    BrowserExited {
        pid: u32,
        normal: bool,
    },
    PlayingAudio(bool),
}

/// A process that belongs to this host's browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostProcess {
    pub pid: u32,
    pub kind: HostProcessKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostProcessKind {
    Browser,
    Renderer,
    Gpu,
    Utility,
    Other,
}

/// Returns the installed WebView2 Runtime version.
pub fn runtime_version() -> Result<String, HostError> {
    let mut version = PWSTR::null();
    // SAFETY: `version` is a valid out-pointer; the call allocates the string with
    // CoTaskMemAlloc and `take_pwstr` frees it.
    unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) }
        .map_err(|_| HostError::RuntimeUnavailable)?;
    let version = take_pwstr(version);
    if version.is_empty() {
        Err(HostError::RuntimeUnavailable)
    } else {
        Ok(version)
    }
}

struct Instance {
    environment: ICoreWebView2Environment,
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    browser_pid: u32,
    exited: Rc<Cell<bool>>,
}

pub struct PlayerHost {
    parent: HWND,
    bounds: Bounds,
    options: HostOptions,
    events: Sender<HostEvent>,
    instance: Option<Instance>,
}

impl fmt::Debug for PlayerHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlayerHost")
            .field("bounds", &self.bounds)
            .field("options", &self.options)
            .field("browser_pid", &self.browser_process_id())
            .finish_non_exhaustive()
    }
}

impl PlayerHost {
    /// Creates the WebView in `parent` and starts loading the content. `parent` must stay alive
    /// until the host is closed.
    pub fn create(
        parent: &impl HasWindowHandle,
        bounds: Bounds,
        options: HostOptions,
        events: Sender<HostEvent>,
    ) -> Result<Self, HostError> {
        if bounds.width < MIN_PLAYER_SIZE || bounds.height < MIN_PLAYER_SIZE {
            return Err(HostError::TooSmall);
        }
        let handle = parent
            .window_handle()
            .map_err(|_| HostError::NoWin32Window)?;
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return Err(HostError::NoWin32Window);
        };
        runtime_version()?;
        let mut host = Self {
            parent: HWND(handle.hwnd.get() as *mut _),
            bounds,
            options,
            events,
            instance: None,
        };
        host.instance = Some(host.start()?);
        Ok(host)
    }

    pub fn options(&self) -> &HostOptions {
        &self.options
    }

    pub fn browser_process_id(&self) -> Option<u32> {
        self.instance.as_ref().map(|instance| instance.browser_pid)
    }

    pub fn set_bounds(&mut self, bounds: Bounds) -> Result<(), HostError> {
        if bounds.width < MIN_PLAYER_SIZE || bounds.height < MIN_PLAYER_SIZE {
            return Err(HostError::TooSmall);
        }
        self.bounds = bounds;
        if let Some(instance) = &self.instance {
            // SAFETY: the controller is alive while the instance is.
            unsafe { instance.controller.SetBounds(bounds.rect()) }?;
        }
        Ok(())
    }

    /// Posts a typed command to the player page.
    pub fn post(&self, command: &HostCommand, generation: Generation) -> Result<(), HostError> {
        let instance = self.instance.as_ref().ok_or(HostError::Incomplete)?;
        let json = HSTRING::from(command.to_json(generation));
        // SAFETY: `json` outlives the call.
        unsafe { instance.webview.PostWebMessageAsJson(&json) }?;
        Ok(())
    }

    pub fn set_muted(&self, muted: bool) -> Result<(), HostError> {
        let instance = self.instance.as_ref().ok_or(HostError::Incomplete)?;
        let webview: ICoreWebView2_8 = instance.webview.cast()?;
        // SAFETY: a property setter on a live interface.
        unsafe { webview.SetIsMuted(muted) }?;
        Ok(())
    }

    /// Runs [`SESSION_SCRIPT`] in the current YouTube Music page and returns its JSON result.
    /// The host runs no other script, and none supplied by a caller.
    pub(crate) fn read_page_session(&self) -> Result<String, HostError> {
        debug_assert_eq!(self.options.content, HostContent::YouTubeMusic);
        let instance = self.instance.as_ref().ok_or(HostError::Incomplete)?;
        let webview = instance.webview.clone();
        let (sender, receiver) = mpsc::channel();
        ExecuteScriptCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| {
                // SAFETY: the script string outlives the call; WebView2 copies it.
                unsafe { webview.ExecuteScript(&HSTRING::from(SESSION_SCRIPT), &handler) }
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |result, json| {
                let _ = sender.send(result.map(|()| json));
                Ok(())
            }),
        )?;
        receiver
            .recv()
            .map_err(|_| HostError::Incomplete)?
            .map_err(HostError::WebView)
    }

    /// Clears the profile's cookies, storage, cache, history and other browsing data through
    /// WebView2's `ClearBrowsingDataAll`, and waits until it completes.
    pub fn clear_browsing_data(&self) -> Result<(), HostError> {
        let instance = self.instance.as_ref().ok_or(HostError::Incomplete)?;
        let webview: ICoreWebView2_13 = instance.webview.cast()?;
        // SAFETY: COM calls on live interfaces.
        let profile: ICoreWebView2Profile2 = unsafe { webview.Profile() }?.cast()?;
        let (sender, receiver) = mpsc::channel();
        ClearBrowsingDataCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| {
                // SAFETY: the handler is a live COM object; WebView2 keeps a reference.
                unsafe { profile.ClearBrowsingDataAll(&handler) }
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |result| {
                let _ = sender.send(result);
                Ok(())
            }),
        )?;
        receiver
            .recv()
            .map_err(|_| HostError::Incomplete)?
            .map_err(HostError::WebView)
    }

    /// Reloads the page after a renderer failure.
    pub fn reload(&self) -> Result<(), HostError> {
        let instance = self.instance.as_ref().ok_or(HostError::Incomplete)?;
        let url = HSTRING::from(self.options.content.start_url(&self.options.identity));
        // SAFETY: `url` outlives the call.
        unsafe { instance.webview.Navigate(&url) }?;
        Ok(())
    }

    /// Replaces the WebView after its browser process failed. Waits for the old browser process
    /// to exit before reusing the profile, as WebView2 requires.
    pub fn recreate(&mut self) -> Result<(), HostError> {
        if let Some(instance) = self.instance.take() {
            // SAFETY: closing an already failed controller is allowed and only returns an error.
            let _ = unsafe { instance.controller.Close() };
            wait_for_exit(&instance.exited, EXIT_TIMEOUT)?;
        }
        self.instance = Some(self.start()?);
        Ok(())
    }

    /// The live processes of this host's browser.
    pub fn processes(&self) -> Result<Vec<HostProcess>, HostError> {
        let instance = self.instance.as_ref().ok_or(HostError::Incomplete)?;
        let environment: ICoreWebView2Environment8 = instance.environment.cast()?;
        // SAFETY: plain COM calls on live interfaces with valid out-pointers.
        unsafe {
            let infos = environment.GetProcessInfos()?;
            let mut count = 0;
            infos.Count(&mut count)?;
            let mut processes = Vec::with_capacity(count as usize);
            for index in 0..count {
                let info = infos.GetValueAtIndex(index)?;
                let mut pid = 0;
                info.ProcessId(&mut pid)?;
                let mut kind = COREWEBVIEW2_PROCESS_KIND::default();
                info.Kind(&mut kind)?;
                let kind = match kind {
                    COREWEBVIEW2_PROCESS_KIND_BROWSER => HostProcessKind::Browser,
                    COREWEBVIEW2_PROCESS_KIND_RENDERER => HostProcessKind::Renderer,
                    COREWEBVIEW2_PROCESS_KIND_GPU => HostProcessKind::Gpu,
                    COREWEBVIEW2_PROCESS_KIND_UTILITY => HostProcessKind::Utility,
                    _ => HostProcessKind::Other,
                };
                processes.push(HostProcess {
                    pid: pid as u32,
                    kind,
                });
            }
            Ok(processes)
        }
    }

    /// Closes the WebView and waits for its browser process to exit. A disposable profile is
    /// deleted afterwards; a persistent one is kept.
    pub fn close(mut self) -> Result<(), HostError> {
        if let Some(instance) = self.instance.take() {
            // SAFETY: closing releases the browser. It fails only when WebView2 already closed
            // the controller, for example because the parent window was destroyed.
            let _ = unsafe { instance.controller.Close() };
            drop(instance.webview);
            drop(instance.controller);
            // The exit event is raised on the environment, so it stays alive until then.
            wait_for_exit(&instance.exited, EXIT_TIMEOUT)?;
            drop(instance.environment);
        }
        if self.options.profile.is_disposable() {
            self.options
                .profile
                .delete(PROFILE_DELETE_TIMEOUT)
                .map_err(HostError::Profile)?;
        }
        Ok(())
    }

    fn start(&self) -> Result<Instance, HostError> {
        let environment = create_environment(&self.options)?;
        let exited = Rc::new(Cell::new(false));
        let controller = create_controller(&environment, self.parent)?;
        // SAFETY: COM calls on interfaces created above, on their owning thread.
        unsafe {
            controller.SetBounds(self.bounds.rect())?;
            controller.SetIsVisible(true)?;
            let webview = controller.CoreWebView2()?;
            let mut browser_pid = 0;
            webview.BrowserProcessId(&mut browser_pid)?;
            self.configure(&webview)?;
            self.subscribe(&environment, &webview, &exited)?;
            let url = HSTRING::from(self.options.content.start_url(&self.options.identity));
            webview.Navigate(&url)?;
            Ok(Instance {
                environment,
                controller,
                webview,
                browser_pid,
                exited,
            })
        }
    }

    unsafe fn configure(&self, webview: &ICoreWebView2) -> windows::core::Result<()> {
        let player = self.options.content == HostContent::Player;
        // SAFETY: plain property setters on a live settings object.
        unsafe {
            let settings = webview.Settings()?;
            settings.SetAreDevToolsEnabled(self.options.dev_tools)?;
            settings.SetAreHostObjectsAllowed(false)?;
            settings.SetIsWebMessageEnabled(player)?;
            settings.SetAreDefaultContextMenusEnabled(!player)?;
            settings.SetIsStatusBarEnabled(false)?;
            settings.SetIsZoomControlEnabled(!player)?;
        }
        Ok(())
    }

    unsafe fn subscribe(
        &self,
        environment: &ICoreWebView2Environment,
        webview: &ICoreWebView2,
        exited: &Rc<Cell<bool>>,
    ) -> windows::core::Result<()> {
        let identity = self.options.identity.clone();
        let content = self.options.content;
        let mut token = 0i64;

        // SAFETY: each handler is a COM object owned by WebView2 after registration. The
        // handlers capture only owned values, run on this thread and outlive no borrowed data.
        unsafe {
            let events = self.events.clone();
            let trusted = identity.clone();
            webview.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut source = PWSTR::null();
                    args.Source(&mut source)?;
                    let source = take_pwstr(source);
                    let event = if trusted.is_trusted_source(&source) {
                        let mut json = PWSTR::null();
                        args.WebMessageAsJson(&mut json)?;
                        match parse_page_message(&take_pwstr(json)) {
                            Ok(message) => HostEvent::Page(message),
                            Err(error) => {
                                HostEvent::MessageRejected(MessageRejection::Invalid(error))
                            }
                        }
                    } else {
                        HostEvent::MessageRejected(MessageRejection::UntrustedSource(
                            redacted_location(&source),
                        ))
                    };
                    let _ = events.send(event);
                    Ok(())
                })),
                &mut token,
            )?;

            let allowed = identity.clone();
            let events = self.events.clone();
            webview.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut uri = PWSTR::null();
                    args.Uri(&mut uri)?;
                    let uri = take_pwstr(uri);
                    if !content.allows_navigation(&allowed, &uri) {
                        args.SetCancel(true)?;
                        let _ = events.send(HostEvent::NavigationBlocked {
                            location: redacted_location(&uri),
                        });
                    }
                    Ok(())
                })),
                &mut token,
            )?;

            let events = self.events.clone();
            webview.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut success = BOOL::default();
                    args.IsSuccess(&mut success)?;
                    let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                    args.WebErrorStatus(&mut status)?;
                    let http_status = args
                        .cast::<ICoreWebView2NavigationCompletedEventArgs2>()
                        .ok()
                        .and_then(|args| {
                            let mut code = 0;
                            args.HttpStatusCode(&mut code).ok()?;
                            (code > 0).then_some(code)
                        });
                    if success.as_bool() {
                        let Some(sender) = sender else { return Ok(()) };
                        let mut source = PWSTR::null();
                        sender.Source(&mut source)?;
                        let _ = events.send(HostEvent::PageLoaded {
                            location: redacted_location(&take_pwstr(source)),
                            http_status,
                        });
                    } else if status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                        let _ = events.send(HostEvent::NavigationFailed {
                            status: status.0,
                            http_status,
                        });
                    }
                    Ok(())
                })),
                &mut token,
            )?;

            let events = self.events.clone();
            webview.add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |sender, _| {
                    let Some(sender) = sender else { return Ok(()) };
                    let mut source = PWSTR::null();
                    sender.Source(&mut source)?;
                    let _ = events.send(HostEvent::PageChanged {
                        location: redacted_location(&take_pwstr(source)),
                    });
                    Ok(())
                })),
                &mut token,
            )?;

            let events = self.events.clone();
            webview.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut uri = PWSTR::null();
                    args.Uri(&mut uri)?;
                    args.SetHandled(true)?;
                    let _ = events.send(HostEvent::NewWindowBlocked {
                        location: redacted_location(&take_pwstr(uri)),
                    });
                    Ok(())
                })),
                &mut token,
            )?;

            let events = self.events.clone();
            webview.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    args.ProcessFailedKind(&mut kind)?;
                    let failure = match kind {
                        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => {
                            ProcessFailure::BrowserExited
                        }
                        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => {
                            ProcessFailure::PageRendererExited
                        }
                        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
                            ProcessFailure::PageUnresponsive
                        }
                        COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED => {
                            ProcessFailure::PlayerFrameExited
                        }
                        _ => ProcessFailure::Auxiliary,
                    };
                    let _ = events.send(HostEvent::ProcessFailed(failure));
                    Ok(())
                })),
                &mut token,
            )?;

            let events = self.events.clone();
            let webview8: ICoreWebView2_8 = webview.cast()?;
            webview8.add_IsDocumentPlayingAudioChanged(
                &IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |sender, _| {
                    let Some(sender) = sender else { return Ok(()) };
                    let sender: ICoreWebView2_8 = sender.cast()?;
                    let mut playing = BOOL::default();
                    sender.IsDocumentPlayingAudio(&mut playing)?;
                    let _ = events.send(HostEvent::PlayingAudio(playing.as_bool()));
                    Ok(())
                })),
                &mut token,
            )?;

            let events = self.events.clone();
            let flag = exited.clone();
            let environment5: ICoreWebView2Environment5 = environment.cast()?;
            environment5.add_BrowserProcessExited(
                &BrowserProcessExitedEventHandler::create(Box::new(move |_, args| {
                    flag.set(true);
                    let Some(args) = args else { return Ok(()) };
                    let mut pid = 0;
                    args.BrowserProcessId(&mut pid)?;
                    let mut kind = COREWEBVIEW2_BROWSER_PROCESS_EXIT_KIND::default();
                    args.BrowserProcessExitKind(&mut kind)?;
                    let _ = events.send(HostEvent::BrowserExited {
                        pid,
                        normal: kind == COREWEBVIEW2_BROWSER_PROCESS_EXIT_KIND_NORMAL,
                    });
                    Ok(())
                })),
                &mut token,
            )?;

            if content == HostContent::Player {
                self.serve_player_page(environment, webview, &mut token)?;
            }
        }
        Ok(())
    }

    /// Serves the player page and script from memory on the identity origin, and records the
    /// `Referer` WebView2 sends with the embedded player's request without changing it.
    unsafe fn serve_player_page(
        &self,
        environment: &ICoreWebView2Environment,
        webview: &ICoreWebView2,
        token: &mut i64,
    ) -> windows::core::Result<()> {
        let identity = self.options.identity.clone();
        let events = self.events.clone();
        let environment = environment.clone();
        let page_filter = HSTRING::from(format!("{}/*", identity.origin()));
        let embed_filter = HSTRING::from(EMBED_FILTER);

        // SAFETY: as in `subscribe`; the response stream copies the static page bytes.
        unsafe {
            let webview22: ICoreWebView2_22 = webview.cast()?;
            webview22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                &page_filter,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_DOCUMENT,
            )?;
            webview22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                &embed_filter,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?;
            webview.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let request = args.Request()?;
                    let mut uri = PWSTR::null();
                    request.Uri(&mut uri)?;
                    let uri = take_pwstr(uri);

                    if uri.starts_with("https://www.youtube.com/embed/") {
                        let headers = request.Headers()?;
                        let name = HSTRING::from("Referer");
                        let mut present = BOOL::default();
                        headers.Contains(&name, &mut present)?;
                        let referer = if present.as_bool() {
                            let mut value = PWSTR::null();
                            headers.GetHeader(&name, &mut value)?;
                            Some(take_pwstr(value))
                        } else {
                            None
                        };
                        let _ = events.send(HostEvent::EmbedRequested { referer });
                        return Ok(());
                    }

                    let (status, reason, body, content_type) = match identity.page_resource(&uri) {
                        Some(resource) => (200, "OK", resource.body(), resource.content_type()),
                        None => (404, "Not Found", "", "text/plain; charset=utf-8"),
                    };
                    let stream = SHCreateMemStream(Some(body.as_bytes()));
                    let headers = HSTRING::from(format!(
                        "Content-Type: {content_type}\r\nCache-Control: no-store\r\n\
                         Referrer-Policy: strict-origin-when-cross-origin\r\n\
                         X-Content-Type-Options: nosniff"
                    ));
                    let response = environment.CreateWebResourceResponse(
                        stream.as_ref(),
                        status,
                        &HSTRING::from(reason),
                        &headers,
                    )?;
                    args.SetResponse(&response)?;
                    Ok(())
                })),
                token,
            )?;
        }
        Ok(())
    }
}

impl Drop for PlayerHost {
    fn drop(&mut self) {
        if let Some(instance) = self.instance.take() {
            // SAFETY: the controller is alive; the profile is left in place because the browser
            // may still be running.
            let _ = unsafe { instance.controller.Close() };
        }
    }
}

fn create_environment(host: &HostOptions) -> Result<ICoreWebView2Environment, HostError> {
    let options = CoreWebView2EnvironmentOptions::default();
    // SAFETY: the options object is not shared yet.
    unsafe {
        options.set_exclusive_user_data_folder_access(true);
        if host.content == HostContent::Player {
            // The page cannot receive the user's click on the native play button, so it would
            // otherwise block unmuted playback started by a command. The player stays visible.
            options.set_additional_browser_arguments(PLAYER_BROWSER_ARGUMENTS.to_owned());
        }
    }
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let user_data = HSTRING::from(host.profile.path().as_os_str());
    let (sender, receiver) = mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| {
            // SAFETY: `user_data` and `options` outlive the call; WebView2 copies them.
            unsafe {
                CreateCoreWebView2EnvironmentWithOptions(
                    PCWSTR::null(),
                    &user_data,
                    &options,
                    &handler,
                )
            }
            .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |result, environment| {
            let _ = sender.send(result.and_then(|()| environment.ok_or_else(|| E_POINTER.into())));
            Ok(())
        }),
    )?;
    receiver
        .recv()
        .map_err(|_| HostError::Incomplete)?
        .map_err(HostError::WebView)
}

fn create_controller(
    environment: &ICoreWebView2Environment,
    parent: HWND,
) -> Result<ICoreWebView2Controller, HostError> {
    let environment = environment.clone();
    let (sender, receiver) = mpsc::channel();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| {
            // SAFETY: the caller guarantees `parent` is a live window.
            unsafe { environment.CreateCoreWebView2Controller(parent, &handler) }
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |result, controller| {
            let _ = sender.send(result.and_then(|()| controller.ok_or_else(|| E_POINTER.into())));
            Ok(())
        }),
    )?;
    receiver
        .recv()
        .map_err(|_| HostError::Incomplete)?
        .map_err(HostError::WebView)
}

/// Dispatches this thread's window messages until `exited` is set.
fn wait_for_exit(exited: &Cell<bool>, timeout: Duration) -> Result<(), HostError> {
    let deadline = Instant::now() + timeout;
    while !exited.get() {
        if Instant::now() >= deadline {
            return Err(HostError::ExitTimeout(timeout));
        }
        if !pump_pending_messages() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Dispatches the messages already queued for this thread. Returns whether there were any.
pub fn pump_pending_messages() -> bool {
    let mut message = MSG::default();
    let mut any = false;
    // SAFETY: standard message loop calls with a valid MSG out-pointer.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            any = true;
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    any
}
