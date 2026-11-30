//! YouTube Music sign-in through Parabolica's own WebView2 profile.
//!
//! The user signs in on Google's page in a visible window; the app never shows a password field
//! and never reads the profile's cookies. [`YouTubeMusicProfile`] is the account's
//! [`ProfileSession`]: it reports the session the YouTube Music page shows, opens that page for
//! sign-in, and clears the profile on disconnect. The account is identified by a digest of the
//! page's account identifier (see [`crate::transport::page_session`]).
//!
//! Google OAuth is not used: the page sign-in is a website session in an app-owned browser
//! profile, not an OAuth authorization, and grants no API token.

use parabolica_provider_contracts::auth::AuthAttempt;
use parabolica_provider_contracts::auth::profile::{ProfileSession, ProfileState};
use parabolica_provider_contracts::error::ProviderError;
use parabolica_provider_contracts::service::AccountIdentity;

use crate::transport::browser::YouTubeMusicBrowser;

#[derive(Debug, Clone)]
pub struct YouTubeMusicProfile {
    browser: YouTubeMusicBrowser,
}

impl YouTubeMusicProfile {
    pub fn new(browser: YouTubeMusicBrowser) -> Self {
        Self { browser }
    }
}

impl ProfileSession for YouTubeMusicProfile {
    fn inspect(&self) -> Result<ProfileState, ProviderError> {
        self.browser.inspect()
    }

    fn sign_in(&self, attempt: &AuthAttempt) -> Result<AccountIdentity, ProviderError> {
        self.browser.sign_in(attempt)
    }

    fn clear(&self) -> Result<(), ProviderError> {
        self.browser.clear()
    }
}
