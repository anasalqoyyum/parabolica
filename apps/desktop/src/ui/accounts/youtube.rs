//! Playing a chosen YouTube Music item in the visible YouTube player (#15).
//!
//! The player runs in its own window on the YouTube Music browser thread and owns decoding and
//! output; the native engine, queue and listening device are not involved. A controller thread
//! owns the `RemotePlaybackSession`, runs commands in order and publishes a [`PlayerView`] that
//! the UI polls. #17 replaces this entry point with queue integration.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, Context, Entity, Global, Role, SharedString, Subscription, Task, TestSupportExt as _,
    Window, div, px,
};
use parabolica_domain::provider::{ProviderId, ProviderItemId, ProviderItemRef};
use parabolica_youtube::playback::{
    BackendFailure, OUTPUT_OWNER, PlayerError, PlayerState, ProviderPlaybackSession, SessionError,
    SessionEvent, TerminalError,
};
use parabolica_youtube::transport::browser::{RemotePlaybackSession, YouTubeMusicBrowser};
use parabolica_youtube::transport::protocol::VideoId;

const POLL: Duration = Duration::from_millis(100);
const EVENT_WAIT: Duration = Duration::from_millis(50);

/// What the panel shows.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct PlayerView {
    pub item: Option<String>,
    pub state: Option<PlayerState>,
    pub position: Duration,
    pub duration: Duration,
    /// A command is waiting for the player.
    pub busy: bool,
    pub problem: Option<String>,
}

impl PlayerView {
    fn apply(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::Ready => {}
            SessionEvent::State {
                state,
                position,
                duration,
                ..
            } => {
                self.state = Some(state);
                self.position = position;
                self.duration = duration;
                if state == PlayerState::Playing {
                    self.problem = None;
                }
            }
            SessionEvent::Progress {
                position, duration, ..
            } => {
                self.position = position;
                self.duration = duration;
            }
            SessionEvent::Error { error, .. } => self.problem = Some(player_error(error)),
            SessionEvent::Recovering(failure) => self.problem = Some(recovering(failure)),
            SessionEvent::Terminal(error) => self.problem = Some(terminal(error)),
            SessionEvent::Closed { .. } => {
                *self = Self {
                    problem: self.problem.take(),
                    ..Self::default()
                };
            }
        }
    }
}

enum Command {
    Load(ProviderItemRef),
    Play,
    Pause,
    Seek(Duration),
    Stop,
    Close,
}

struct Published {
    version: u64,
    view: PlayerView,
}

/// The playback controller and the view the UI last applied.
pub(super) struct YouTubePlayback {
    commands: Sender<Command>,
    published: Arc<Mutex<Published>>,
    seen: u64,
    pub view: PlayerView,
    _quit: Subscription,
    _poll: Task<()>,
}

impl Global for YouTubePlayback {}

/// Starts the playback controller over `player`. Quitting closes the player and the browser.
pub(super) fn init(browser: YouTubeMusicBrowser, player: RemotePlaybackSession, cx: &mut App) {
    let (commands, receiver) = mpsc::channel();
    let published = Arc::new(Mutex::new(Published {
        version: 0,
        view: PlayerView::default(),
    }));
    {
        let published = published.clone();
        thread::Builder::new()
            .name("youtube-music-playback".to_owned())
            .spawn(move || run(player, receiver, published))
            .expect("start the YouTube Music playback thread");
    }
    let quit = cx.on_app_quit(move |_| {
        // The browser closes its windows and waits for WebView2 to exit before the app does.
        browser.shutdown();
        async {}
    });
    let poll = cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(POLL).await;
            cx.update(|cx| {
                let playback = cx.global_mut::<YouTubePlayback>();
                let published = playback.published.lock().unwrap();
                if published.version == playback.seen {
                    return;
                }
                let (version, view) = (published.version, published.view.clone());
                drop(published);
                playback.seen = version;
                playback.view = view;
                cx.refresh_windows();
            });
        }
    });
    cx.set_global(YouTubePlayback {
        commands,
        published,
        seen: 0,
        view: PlayerView::default(),
        _quit: quit,
        _poll: poll,
    });
}

fn run(
    mut session: RemotePlaybackSession,
    commands: Receiver<Command>,
    published: Arc<Mutex<Published>>,
) {
    let mut view = PlayerView::default();
    let publish = |view: &PlayerView| {
        let mut published = published.lock().unwrap();
        published.version += 1;
        published.view = view.clone();
    };
    loop {
        match commands.recv_timeout(EVENT_WAIT) {
            Ok(command) => {
                view.busy = true;
                publish(&view);
                let result = match command {
                    Command::Load(item) => {
                        view.item = Some(item.item.0.clone());
                        view.state = None;
                        view.position = Duration::ZERO;
                        view.duration = Duration::ZERO;
                        session.load(item, Duration::ZERO).map(drop)
                    }
                    Command::Play => session.play(),
                    Command::Pause => session.pause(),
                    // A paused player reports no new state after a seek.
                    Command::Seek(position) => session.seek(position).inspect(|()| {
                        view.position = position;
                    }),
                    Command::Stop => session.stop(),
                    Command::Close => session.close(),
                };
                view.busy = false;
                view.problem = result.err().map(session_error);
                publish(&view);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let mut changed = false;
        while let Some(event) = session.poll_event() {
            view.apply(event);
            changed = true;
        }
        if changed {
            publish(&view);
        }
    }
}

fn send(command: Command, cx: &App) {
    if let Some(playback) = cx.try_global::<YouTubePlayback>() {
        let _ = playback.commands.send(command);
    }
}

pub(super) fn is_available(cx: &App) -> bool {
    cx.has_global::<YouTubePlayback>()
}

fn session_error(error: SessionError) -> String {
    match error {
        SessionError::UnsupportedItem => "Not a YouTube video.".to_owned(),
        SessionError::NoItem => "Nothing is loaded.".to_owned(),
        SessionError::NotReady => {
            "The player is not ready. Wait for YouTube Music sign-in or loading to finish."
                .to_owned()
        }
        SessionError::Terminal(error) => terminal(error),
        SessionError::Host => "The player window did not accept the command.".to_owned(),
    }
}

fn terminal(error: TerminalError) -> String {
    match error {
        TerminalError::RuntimeUnavailable => {
            "The Microsoft Edge WebView2 Runtime is not available.".to_owned()
        }
        TerminalError::RecoveryExhausted(_) => {
            "The player stopped after repeated browser failures. Play again to reopen it."
                .to_owned()
        }
    }
}

fn recovering(failure: BackendFailure) -> String {
    match failure {
        BackendFailure::ApiUnavailable
        | BackendFailure::PageLoadFailed
        | BackendFailure::ReadyTimeout => "The YouTube player did not load. Retrying.".to_owned(),
        _ => "The player's browser stopped. Restoring playback.".to_owned(),
    }
}

fn player_error(error: PlayerError) -> String {
    match error {
        PlayerError::InvalidRequest => "YouTube rejected the request.".to_owned(),
        PlayerError::PlayerFailure => "YouTube's player could not play this item.".to_owned(),
        PlayerError::NotFound => "This video is unavailable or private.".to_owned(),
        PlayerError::EmbeddingNotAllowed => {
            "The owner does not allow this video to play outside YouTube.".to_owned()
        }
        PlayerError::MissingEmbedderIdentity => {
            "YouTube did not accept the player's app identity.".to_owned()
        }
        PlayerError::Other(code) => format!("YouTube player error {code}."),
    }
}

fn clock(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn state_label(view: &PlayerView) -> &'static str {
    if view.item.is_none() {
        return "Not playing";
    }
    match view.state {
        None | Some(PlayerState::Unstarted) => "Loading",
        Some(PlayerState::Cued) => "Ready",
        Some(PlayerState::Buffering) => "Buffering",
        Some(PlayerState::Playing) => "Playing",
        Some(PlayerState::Paused) => "Paused",
        Some(PlayerState::Ended) => "Ended",
    }
}

/// The panel under the YouTube Music account card.
pub(super) struct YouTubePanel {
    input: Entity<InputState>,
    seek: Entity<SliderState>,
    /// Where the user is dragging the seek slider, as a fraction of the duration.
    dragging: Option<f32>,
    invalid: bool,
    _subscriptions: [Subscription; 1],
}

impl YouTubePanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Video ID or link"));
        let seek = cx.new(|_| SliderState::new().min(0.).max(1.).step(0.001));
        let subscriptions = [cx.subscribe(&seek, |this, _, event: &SliderEvent, cx| {
            match event {
                SliderEvent::Change(value) => this.dragging = Some(value.end()),
                SliderEvent::Release(value) => {
                    this.dragging = None;
                    let duration = cx.global::<YouTubePlayback>().view.duration;
                    let fraction = f64::from(value.end().clamp(0., 1.));
                    send(Command::Seek(duration.mul_f64(fraction)), cx);
                }
            }
            cx.notify();
        })];
        Self {
            input,
            seek,
            dragging: None,
            invalid: false,
            _subscriptions: subscriptions,
        }
    }

    fn play_input(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        match VideoId::from_input(&text) {
            Ok(video) => {
                self.invalid = false;
                send(
                    Command::Load(ProviderItemRef {
                        provider: ProviderId::YouTubeMusic,
                        item: ProviderItemId(video.as_str().to_owned()),
                    }),
                    cx,
                );
            }
            Err(_) => self.invalid = true,
        }
        cx.notify();
    }
}

impl Render for YouTubePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.global::<YouTubePlayback>().view.clone();
        let loaded = view.item.is_some();
        let playing = matches!(
            view.state,
            Some(PlayerState::Playing | PlayerState::Buffering)
        );
        let can_control = loaded && view.state.is_some() && !view.busy;
        let has_duration = !view.duration.is_zero();

        let fraction = match self.dragging {
            Some(fraction) => fraction,
            None if has_duration => {
                (view.position.as_secs_f64() / view.duration.as_secs_f64()).clamp(0., 1.) as f32
            }
            None => 0.,
        };
        if self.dragging.is_none() && self.seek.read(cx).value().end() != fraction {
            self.seek
                .update(cx, |seek, cx| seek.set_value(fraction, window, cx));
        }
        let shown = match self.dragging {
            Some(fraction) => view.duration.mul_f64(f64::from(fraction)),
            None => view.position,
        };
        let status: SharedString = match &view.item {
            Some(item) if has_duration => format!(
                "{} · {item} · {} / {}",
                state_label(&view),
                clock(shown),
                clock(view.duration)
            )
            .into(),
            Some(item) => format!("{} · {item}", state_label(&view)).into(),
            None => state_label(&view).into(),
        };
        let problem = if self.invalid {
            Some(
                "Enter an 11-character video ID or a YouTube or YouTube Music watch link."
                    .to_owned(),
            )
        } else {
            view.problem.clone()
        };
        let output: SharedString =
            format!("Output: {OUTPUT_OWNER} · Sample format: Unavailable").into();
        let theme = cx.theme();

        v_flex()
            .id("youtube-player")
            .test_support()
            .role(Role::Group)
            .aria_label("Play from YouTube Music")
            .gap_3()
            .pt_3()
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("youtube-player-title")
                    .role(Role::Heading)
                    .aria_level(3)
                    .aria_label("Play from YouTube Music")
                    .font_semibold()
                    .child("Play from YouTube Music"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Input::new(&self.input)
                            .id("youtube-player-item")
                            .aria_label("Video ID or link")
                            .w(px(320.)),
                    )
                    .child(
                        Button::new("youtube-player-play-item")
                            .primary()
                            .label("Play")
                            .loading(view.busy)
                            .disabled(view.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.play_input(cx))),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("youtube-player-toggle")
                            .outline()
                            .label(if playing { "Pause" } else { "Resume" })
                            .disabled(!can_control)
                            .on_click(move |_, _, cx| {
                                send(
                                    if playing {
                                        Command::Pause
                                    } else {
                                        Command::Play
                                    },
                                    cx,
                                )
                            }),
                    )
                    .child(
                        Button::new("youtube-player-stop")
                            .outline()
                            .label("Stop")
                            .disabled(!can_control)
                            .on_click(|_, _, cx| send(Command::Stop, cx)),
                    )
                    .child(
                        Button::new("youtube-player-close")
                            .ghost()
                            .label("Close player")
                            .disabled(!loaded || view.busy)
                            .on_click(|_, _, cx| send(Command::Close, cx)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(
                        div()
                            .id("youtube-player-status")
                            .test_support()
                            .role(Role::Label)
                            .aria_value(status.clone())
                            .flex_shrink_0()
                            .child(status),
                    )
                    .child(
                        Slider::new(&self.seek)
                            .accessibility_label("YouTube seek")
                            .disabled(!can_control || !has_duration)
                            .flex_1(),
                    ),
            )
            .child(
                div()
                    .id("youtube-player-output")
                    .test_support()
                    .role(Role::Label)
                    .aria_value(output.clone())
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(output),
            )
            .child(
                div()
                    .id("youtube-player-note")
                    .role(Role::Label)
                    .aria_value(NOTE)
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(NOTE),
            )
            .when_some(problem, |this, text| {
                let text = SharedString::from(text);
                this.child(
                    div()
                        .id("youtube-player-problem")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(text.clone())
                        .text_sm()
                        .text_color(theme.warning)
                        .child(text),
                )
            })
    }
}

const NOTE: &str =
    "Plays in a separate YouTube window, which must stay open. Minimizing it pauses playback.";

#[cfg(test)]
mod tests {
    use super::*;
    use parabolica_youtube::playback::Generation;

    #[test]
    fn closing_the_player_resets_the_view_but_keeps_the_problem() {
        let mut view = PlayerView {
            item: Some("M7lc1UVf-VE".to_owned()),
            state: Some(PlayerState::Playing),
            position: Duration::from_secs(4),
            duration: Duration::from_secs(60),
            busy: false,
            problem: None,
        };
        view.apply(SessionEvent::Error {
            generation: Generation::new(1),
            error: PlayerError::NotFound,
        });
        view.apply(SessionEvent::Closed {
            generation: Generation::new(1),
        });
        assert_eq!(view.item, None);
        assert_eq!(view.state, None);
        assert_eq!(
            view.problem.as_deref(),
            Some("This video is unavailable or private.")
        );
    }

    #[test]
    fn playing_clears_an_earlier_problem() {
        let mut view = PlayerView {
            item: Some("M7lc1UVf-VE".to_owned()),
            problem: Some("The player's browser stopped. Restoring playback.".to_owned()),
            ..PlayerView::default()
        };
        view.apply(SessionEvent::State {
            generation: Generation::new(1),
            state: PlayerState::Playing,
            position: Duration::from_secs(1),
            duration: Duration::from_secs(60),
        });
        assert_eq!(view.problem, None);
        assert_eq!(state_label(&view), "Playing");
    }
}
