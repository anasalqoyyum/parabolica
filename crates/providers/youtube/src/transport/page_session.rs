//! Whether a YouTube Music page is signed in, and as which account.
//!
//! After a top-level load of `music.youtube.com`, the host runs [`SESSION_SCRIPT`] once in the
//! page. It reads two values of the page's own `ytcfg` configuration: `LOGGED_IN` and
//! `DATASYNC_ID`, the page's identifier for the signed-in account. No cookie, token or other
//! page data is read. The identifier is reduced to a SHA-256 digest before it leaves this module,
//! so only that digest is ever stored or compared.

use parabolica_domain::provider::UnavailableReason;
use parabolica_provider_contracts::auth::profile::ProfileState;
use parabolica_provider_contracts::error::{ProviderError, ProviderErrorKind};
use parabolica_provider_contracts::service::{AccountIdentity, ServiceId};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use url::Url;

/// The only script the host runs in a YouTube Music page. It returns `null` when the page has no
/// `ytcfg`, such as a consent or error page.
pub const SESSION_SCRIPT: &str = r#"(() => {
  const config = window.ytcfg;
  if (!config || typeof config.get !== "function") return null;
  const account = config.get("DATASYNC_ID");
  return {
    loggedIn: config.get("LOGGED_IN") === true,
    account: typeof account === "string" ? account : null,
  };
})()"#;

/// What the card shows for the account. The page exposes no display name without reading the
/// account menu, which the host does not do.
pub const ACCOUNT_DISPLAY_NAME: &str = "Google account";

const SERVICE: ServiceId = ServiceId::YOUTUBE_MUSIC;
const MUSIC_HOST: &str = "music.youtube.com";
/// Separates the digest input from other uses of the same identifier.
const ACCOUNT_KEY_CONTEXT: &[u8] = b"parabolica/youtube-music/account\0";
/// Upper bound on the script's JSON result.
const MAX_REPORT_BYTES: usize = 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Report {
    logged_in: bool,
    account: Option<String>,
}

/// Whether a loaded top-level page is YouTube Music itself. Google can show a consent or sign-in
/// interstitial first, which only appears to a signed-out visitor.
pub fn is_music_page(location: &str) -> bool {
    Url::parse(location)
        .is_ok_and(|url| url.scheme() == "https" && url.host_str() == Some(MUSIC_HOST))
}

/// The session [`SESSION_SCRIPT`] reported, from its JSON result.
pub fn parse_session(json: &str) -> Result<ProfileState, ProviderError> {
    if json.len() > MAX_REPORT_BYTES {
        return Err(protocol(
            "the YouTube Music page returned an oversized session report",
        ));
    }
    let report: Option<Report> = serde_json::from_str(json)
        .map_err(|_| protocol("the YouTube Music page returned an unreadable session report"))?;
    let Some(report) = report else {
        return Err(protocol(
            "the YouTube Music page did not load its configuration",
        ));
    };
    if !report.logged_in {
        return Ok(ProfileState::SignedOut);
    }
    match report
        .account
        .filter(|account| !account.trim_matches('|').is_empty())
    {
        Some(account) => Ok(ProfileState::SignedIn(account_identity(&account))),
        None => Err(protocol(
            "YouTube Music reported a sign-in without an account identifier",
        )),
    }
}

/// The stored identity for a page's account identifier: `ytm-` and the first 128 bits of a
/// SHA-256 digest, in hex.
pub fn account_identity(datasync_id: &str) -> AccountIdentity {
    let digest = Sha256::new()
        .chain_update(ACCOUNT_KEY_CONTEXT)
        .chain_update(datasync_id.as_bytes())
        .finalize();
    let hex: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    AccountIdentity {
        id: format!("ytm-{hex}"),
        display_name: ACCOUNT_DISPLAY_NAME.to_owned(),
    }
}

/// The restriction a YouTube Music HTTP status reports, if any.
pub fn http_restriction(status: i32) -> Option<UnavailableReason> {
    match status {
        429 => Some(UnavailableReason::RateLimited { retry_after: None }),
        403 => Some(UnavailableReason::Blocked(
            "YouTube Music refused the request".to_owned(),
        )),
        451 => Some(UnavailableReason::RegionRestricted),
        _ => None,
    }
}

pub fn protocol(detail: &str) -> ProviderError {
    ProviderError::new(
        SERVICE,
        ProviderErrorKind::Protocol {
            detail: detail.to_owned(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signed_out_page_is_signed_out() {
        assert_eq!(
            parse_session(r#"{"loggedIn":false,"account":null}"#),
            Ok(ProfileState::SignedOut)
        );
        assert_eq!(
            parse_session(r#"{"loggedIn":false,"account":"abc||"}"#),
            Ok(ProfileState::SignedOut)
        );
    }

    #[test]
    fn a_signed_in_page_reports_a_digest_of_its_account() {
        let ProfileState::SignedIn(account) =
            parse_session(r#"{"loggedIn":true,"account":"112233445566||"}"#).unwrap()
        else {
            panic!("expected a signed-in session");
        };
        assert!(account.id.starts_with("ytm-"));
        assert_eq!(account.id.len(), 4 + 32);
        assert!(!account.id.contains("112233445566"));
        assert_eq!(account.display_name, ACCOUNT_DISPLAY_NAME);
        assert_eq!(account, account_identity("112233445566||"));
        assert_ne!(account, account_identity("112233445567||"));
    }

    #[test]
    fn a_sign_in_without_an_account_is_an_error() {
        for json in [
            r#"{"loggedIn":true,"account":null}"#,
            r#"{"loggedIn":true,"account":"||"}"#,
            r#"{"loggedIn":true,"account":""}"#,
        ] {
            assert!(matches!(
                parse_session(json),
                Err(ProviderError {
                    kind: ProviderErrorKind::Protocol { .. },
                    ..
                })
            ));
        }
    }

    #[test]
    fn malformed_or_missing_reports_are_errors_without_echoing_them() {
        for json in [
            "null",
            "",
            "{}",
            r#"{"loggedIn":"yes","account":null}"#,
            r#"{"loggedIn":true,"account":"a","cookie":"SID=secret"}"#,
            "\"SID=secret\"",
        ] {
            let error = parse_session(json).unwrap_err();
            assert!(!error.to_string().contains("secret"), "{error}");
        }
        let oversized = format!(r#"{{"loggedIn":true,"account":"{}"}}"#, "a".repeat(2000));
        assert!(parse_session(&oversized).is_err());
    }

    #[test]
    fn only_https_music_youtube_com_is_the_music_page() {
        assert!(is_music_page("https://music.youtube.com/"));
        assert!(is_music_page("https://music.youtube.com/library"));
        for location in [
            "https://consent.youtube.com/m",
            "https://accounts.google.com/v3/signin/identifier",
            "http://music.youtube.com/",
            "https://music.youtube.com.evil.example/",
            "about:blank",
        ] {
            assert!(!is_music_page(location), "{location}");
        }
    }

    #[test]
    fn rate_limits_and_refusals_are_restrictions() {
        assert_eq!(
            http_restriction(429),
            Some(UnavailableReason::RateLimited { retry_after: None })
        );
        assert!(matches!(
            http_restriction(403),
            Some(UnavailableReason::Blocked(_))
        ));
        assert_eq!(
            http_restriction(451),
            Some(UnavailableReason::RegionRestricted)
        );
        assert_eq!(http_restriction(200), None);
        assert_eq!(http_restriction(500), None);
    }
}
