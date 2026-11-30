//! The browser transport for the visible YouTube player and the YouTube Music session: the
//! embedder identity, the typed messages between the host and the player page, session and
//! recovery rules, the page-session check, and the Windows WebView2 host and its thread.

pub mod browser;
pub mod identity;
pub mod navigation;
pub mod page_session;
pub mod protocol;
pub mod recovery;
pub mod session;
#[cfg(windows)]
pub mod webview2;
