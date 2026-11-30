//! The embedder identity YouTube requires from WebView hosts.
//!
//! YouTube's required minimum functionality asks a desktop WebView to identify the app through
//! the HTTP `Referer`, as an `https://` URL whose host is the app ID registered with the OS. The
//! host serves its player page from that origin, so the browser sends it as the `Referer` and the
//! IFrame API's `origin` without the page or the host forging headers.

use std::fmt;

use url::Url;

/// Path of the player page on the identity origin.
pub const PLAYER_PAGE_PATH: &str = "/player.html";
/// Path of the player page's script on the identity origin.
pub const PLAYER_SCRIPT_PATH: &str = "/player.js";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentityError {
    #[error("the app ID must be a reverse-DNS name with at least two labels")]
    NotReverseDns,
    #[error("the app ID label {0:?} is not a valid host label")]
    InvalidLabel(String),
}

/// The app ID used as the player page's origin, for example `parabolica.desktop`.
#[derive(Clone, PartialEq, Eq)]
pub struct EmbedIdentity {
    host: String,
}

impl EmbedIdentity {
    /// Builds the identity from the app ID Windows knows the app by (its AppUserModelID). Host
    /// names are case-insensitive, so the ID is lowercased.
    pub fn from_app_id(app_id: &str) -> Result<Self, IdentityError> {
        let host = app_id.to_ascii_lowercase();
        let labels: Vec<&str> = host.split('.').collect();
        if labels.len() < 2 || host.len() > 253 {
            return Err(IdentityError::NotReverseDns);
        }
        for label in &labels {
            let valid = !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
            if !valid {
                return Err(IdentityError::InvalidLabel((*label).to_owned()));
            }
        }
        Ok(Self { host })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// `https://<app id>`, the value YouTube receives as the embedder's origin.
    pub fn origin(&self) -> String {
        format!("https://{}", self.host)
    }

    /// The `Referer` the browser sends for the player iframe under the
    /// `strict-origin-when-cross-origin` policy.
    pub fn referer(&self) -> String {
        format!("https://{}/", self.host)
    }

    pub fn player_page_url(&self) -> String {
        format!("https://{}{PLAYER_PAGE_PATH}", self.host)
    }

    /// Whether `uri` names a document on this identity's origin. Only the player page itself may
    /// post messages to the host, so anything else — another host, scheme or port, a URL with
    /// credentials or an unparsable value — is rejected.
    pub fn is_trusted_source(&self, uri: &str) -> bool {
        let Ok(url) = Url::parse(uri) else {
            return false;
        };
        url.scheme() == "https"
            && url.host_str() == Some(self.host.as_str())
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    }

    /// The page resource the host serves for `uri`, if it is one of its own.
    pub fn page_resource(&self, uri: &str) -> Option<PageResource> {
        if !self.is_trusted_source(uri) {
            return None;
        }
        let url = Url::parse(uri).ok()?;
        match url.path() {
            PLAYER_PAGE_PATH => Some(PageResource::PlayerPage),
            PLAYER_SCRIPT_PATH => Some(PageResource::PlayerScript),
            _ => None,
        }
    }
}

impl fmt::Debug for EmbedIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("EmbedIdentity").field(&self.host).finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageResource {
    PlayerPage,
    PlayerScript,
}

impl PageResource {
    pub fn body(self) -> &'static str {
        match self {
            Self::PlayerPage => include_str!("page/player.html"),
            Self::PlayerScript => include_str!("page/player.js"),
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::PlayerPage => "text/html; charset=utf-8",
            Self::PlayerScript => "text/javascript; charset=utf-8",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> EmbedIdentity {
        EmbedIdentity::from_app_id("Parabolica.Desktop").expect("valid app ID")
    }

    #[test]
    fn app_id_becomes_a_lowercase_https_origin() {
        let identity = identity();
        assert_eq!(identity.origin(), "https://parabolica.desktop");
        assert_eq!(identity.referer(), "https://parabolica.desktop/");
        assert_eq!(
            identity.player_page_url(),
            "https://parabolica.desktop/player.html"
        );
    }

    #[test]
    fn rejects_app_ids_that_are_not_host_names() {
        assert_eq!(
            EmbedIdentity::from_app_id("Parabolica"),
            Err(IdentityError::NotReverseDns)
        );
        assert!(matches!(
            EmbedIdentity::from_app_id("parabolica..desktop"),
            Err(IdentityError::InvalidLabel(_))
        ));
        assert!(matches!(
            EmbedIdentity::from_app_id("parabolica.desk top"),
            Err(IdentityError::InvalidLabel(_))
        ));
        assert!(matches!(
            EmbedIdentity::from_app_id("-parabolica.desktop"),
            Err(IdentityError::InvalidLabel(_))
        ));
    }

    #[test]
    fn trusts_only_the_exact_https_origin() {
        let identity = identity();
        assert!(identity.is_trusted_source("https://parabolica.desktop/player.html"));
        assert!(identity.is_trusted_source("https://PARABOLICA.desktop/player.html?x=1#y"));

        for uri in [
            "http://parabolica.desktop/player.html",
            "https://parabolica.desktop:8443/player.html",
            "https://evil.parabolica.desktop/player.html",
            "https://parabolica.desktop.evil.example/player.html",
            "https://user:pass@parabolica.desktop/player.html",
            "https://www.youtube.com/embed/M7lc1UVf-VE",
            "file:///C:/player.html",
            "about:blank",
            "",
            "not a url",
        ] {
            assert!(!identity.is_trusted_source(uri), "{uri} must be rejected");
        }
    }

    #[test]
    fn serves_only_its_own_page_resources() {
        let identity = identity();
        assert_eq!(
            identity.page_resource("https://parabolica.desktop/player.html"),
            Some(PageResource::PlayerPage)
        );
        assert_eq!(
            identity.page_resource("https://parabolica.desktop/player.js?v=1"),
            Some(PageResource::PlayerScript)
        );
        assert_eq!(
            identity.page_resource("https://parabolica.desktop/other.html"),
            None
        );
        assert_eq!(
            identity.page_resource("https://example.com/player.html"),
            None
        );
    }
}
