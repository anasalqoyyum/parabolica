//! The Windows WebView2 host for the visible YouTube player.

#![allow(unsafe_code)]

mod browser;
mod host;
mod profile;
mod session;

pub(crate) use browser::spawn_browser_thread;

pub use host::{
    Bounds, HostError, HostEvent, HostOptions, HostProcess, HostProcessKind, MIN_PLAYER_SIZE,
    MessageRejection, PlayerHost, pump_pending_messages, runtime_version,
};
pub use profile::ProfileDir;
pub use session::WebView2PlaybackSession;
