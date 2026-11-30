//! Sign-in held by a browser profile the app owns, such as a WebView2 user data folder.
//!
//! The browser keeps the session cookies in its own profile storage. The app never reads, copies
//! or saves them: a [`ProfileSession`] only reports whether the profile is signed in and to which
//! account, shows the provider's own sign-in page, and clears the profile on disconnect. The
//! credential store holds only the account reference ([`StoredCredential::reference`]).
//!
//! [`StoredCredential::reference`]: crate::credentials::StoredCredential::reference

use std::fmt;

use super::AuthAttempt;
use crate::error::ProviderError;
use crate::service::AccountIdentity;

/// What the provider's page reported for the profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileState {
    SignedOut,
    SignedIn(AccountIdentity),
}

/// A provider session kept in an app-owned browser profile. Methods block; call them off the UI
/// thread. Implementations must never collect a password in native UI: the user signs in on the
/// provider's own page.
pub trait ProfileSession: Send + Sync + fmt::Debug {
    /// Loads the provider in the profile and reports the session the service sees. A profile
    /// folder on disk is not evidence of a sign-in. An unreachable service is a
    /// [`ProviderErrorKind::Unavailable`](crate::error::ProviderErrorKind::Unavailable) error.
    fn inspect(&self) -> Result<ProfileState, ProviderError>;

    /// Shows the provider's sign-in page in a visible window on the profile and returns the
    /// account once the page reports it signed in. Ends with a cancelled error when the user
    /// closes the window or [`AuthAttempt::is_cancelled`] becomes true.
    fn sign_in(&self, attempt: &AuthAttempt) -> Result<AccountIdentity, ProviderError>;

    /// Stops everything using the profile, clears its cookies and browsing data, waits for the
    /// browser to exit and confirms that a fresh load is signed out.
    fn clear(&self) -> Result<(), ProviderError>;
}
