//! Which top-level pages the WebView may show, and how locations are logged.

use url::Url;

use super::identity::{EmbedIdentity, PageResource};

/// What the WebView hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostContent {
    /// The official IFrame player page on the identity origin. The page cannot navigate away.
    Player,
    /// A full YouTube Music page, for the account comparison test. Top-level navigation stays
    /// on YouTube and Google's own HTTPS pages, which include Google sign-in.
    YouTubeMusic,
}

pub const YOUTUBE_MUSIC_URL: &str = "https://music.youtube.com/";

impl HostContent {
    pub fn start_url(self, identity: &EmbedIdentity) -> String {
        match self {
            Self::Player => identity.player_page_url(),
            Self::YouTubeMusic => YOUTUBE_MUSIC_URL.to_owned(),
        }
    }

    pub fn allows_navigation(self, identity: &EmbedIdentity, uri: &str) -> bool {
        match self {
            Self::Player => identity.page_resource(uri) == Some(PageResource::PlayerPage),
            Self::YouTubeMusic => {
                let Ok(url) = Url::parse(uri) else {
                    return false;
                };
                url.scheme() == "https"
                    && url.port().is_none()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url
                        .host_str()
                        .is_some_and(is_youtube_or_google_sign_in_host)
            }
        }
    }
}

/// YouTube and `google.com` hosts, plus Google's regional sign-in hosts. After sign-in, Google
/// sets the session on the user's country domain by redirecting through
/// `accounts.google.<country>/accounts/SetSID`, so `accounts.google.co.id` must load for an
/// Indonesian account. Only the `accounts` host of Google's published domains is allowed.
fn is_youtube_or_google_sign_in_host(host: &str) -> bool {
    let within = |domain: &str| {
        host == domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    };
    within("youtube.com")
        || within("google.com")
        || host
            .strip_prefix("accounts.google.")
            .is_some_and(|country| GOOGLE_DOMAIN_SUFFIXES.contains(&country))
}

/// The suffixes after `google.` in <https://www.google.com/supported_domains>, read 2026-11-30.
const GOOGLE_DOMAIN_SUFFIXES: [&str; 187] = [
    "com", "ad", "ae", "com.af", "com.ag", "al", "am", "co.ao", "com.ar", "as", "at", "com.au",
    "az", "ba", "com.bd", "be", "bf", "bg", "com.bh", "bi", "bj", "com.bn", "com.bo", "com.br",
    "bs", "bt", "co.bw", "by", "com.bz", "ca", "cd", "cf", "cg", "ch", "ci", "co.ck", "cl", "cm",
    "cn", "com.co", "co.cr", "com.cu", "cv", "com.cy", "cz", "de", "dj", "dk", "dm", "com.do",
    "dz", "com.ec", "ee", "com.eg", "es", "com.et", "fi", "com.fj", "fm", "fr", "ga", "ge", "gg",
    "com.gh", "com.gi", "gl", "gm", "gr", "com.gt", "gy", "com.hk", "hn", "hr", "ht", "hu",
    "co.id", "ie", "co.il", "im", "co.in", "iq", "is", "it", "je", "com.jm", "jo", "co.jp",
    "co.ke", "com.kh", "ki", "kg", "co.kr", "com.kw", "kz", "la", "com.lb", "li", "lk", "co.ls",
    "lt", "lu", "lv", "com.ly", "co.ma", "md", "me", "mg", "mk", "ml", "com.mm", "mn", "com.mt",
    "mu", "mv", "mw", "com.mx", "com.my", "co.mz", "com.na", "com.ng", "com.ni", "ne", "nl", "no",
    "com.np", "nr", "nu", "co.nz", "com.om", "com.pa", "com.pe", "com.pg", "com.ph", "com.pk",
    "pl", "pn", "com.pr", "ps", "pt", "com.py", "com.qa", "ro", "ru", "rw", "com.sa", "com.sb",
    "sc", "se", "com.sg", "sh", "si", "sk", "com.sl", "sn", "so", "sm", "sr", "st", "com.sv", "td",
    "tg", "co.th", "com.tj", "tl", "tm", "tn", "to", "com.tr", "tt", "com.tw", "co.tz", "com.ua",
    "co.ug", "co.uk", "com.uy", "co.uz", "com.vc", "co.ve", "co.vi", "com.vn", "vu", "ws", "rs",
    "co.za", "co.zm", "co.zw", "cat",
];

/// `scheme://host/path` without the query or fragment, which can hold account or session
/// parameters. Unparsable values are replaced.
pub fn redacted_location(uri: &str) -> String {
    match Url::parse(uri) {
        Ok(url) => match url.host_str() {
            Some(host) => format!("{}://{host}{}", url.scheme(), url.path()),
            None => format!("{}:", url.scheme()),
        },
        Err(_) => "<invalid>".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> EmbedIdentity {
        EmbedIdentity::from_app_id("parabolica.desktop").unwrap()
    }

    #[test]
    fn the_player_cannot_leave_its_page() {
        let identity = identity();
        let player = HostContent::Player;
        assert!(player.allows_navigation(&identity, &identity.player_page_url()));
        for uri in [
            "https://parabolica.desktop/player.js",
            "https://www.youtube.com/watch?v=M7lc1UVf-VE",
            "https://accounts.google.com/",
            "http://parabolica.desktop/player.html",
        ] {
            assert!(!player.allows_navigation(&identity, uri), "{uri}");
        }
    }

    #[test]
    fn youtube_music_stays_on_youtube_and_google_https_pages() {
        let identity = identity();
        let music = HostContent::YouTubeMusic;
        for uri in [
            YOUTUBE_MUSIC_URL,
            "https://www.youtube.com/",
            "https://accounts.google.com/ServiceLogin?service=youtube",
            "https://consent.youtube.com/m",
            "https://google.com/",
        ] {
            assert!(music.allows_navigation(&identity, uri), "{uri}");
        }
        for uri in [
            "http://music.youtube.com/",
            "https://youtube.com.evil.example/",
            "https://evilyoutube.com/",
            "https://notgoogle.com/",
            "https://music.youtube.com:444/",
            "https://user@accounts.google.com/",
            "javascript:alert(1)",
            "file:///C:/",
        ] {
            assert!(!music.allows_navigation(&identity, uri), "{uri}");
        }
    }

    #[test]
    fn regional_google_sign_in_hops_are_allowed() {
        let identity = identity();
        let music = HostContent::YouTubeMusic;
        for uri in [
            "https://accounts.google.co.id/accounts/SetSID?ssdc=1&sidt=x",
            "https://accounts.google.co.uk/accounts/SetSID",
            "https://accounts.google.com.au/accounts/SetSID",
            "https://accounts.google.de/accounts/SetSID",
            "https://accounts.google.cat/accounts/SetSID",
            "https://accounts.youtube.com/accounts/SetSID",
            "https://accounts.google.com/v3/signin/identifier",
            "https://myaccount.google.com/verification/selfie/precollection",
        ] {
            assert!(music.allows_navigation(&identity, uri), "{uri}");
        }
        for uri in [
            "http://accounts.google.co.id/accounts/SetSID",
            "https://accounts.google.co.id:8443/accounts/SetSID",
            "https://user@accounts.google.co.id/accounts/SetSID",
            "https://www.google.co.id/",
            "https://evil.accounts.google.co.id/",
            "https://accounts.google.co.xx/accounts/SetSID",
            "https://accounts.google.evil.example/accounts/SetSID",
            "https://accounts.google.co.id.evil.example/accounts/SetSID",
            "https://accounts.google.cats/",
            "https://accounts.google./",
            "https://accounts.googleco.id/",
        ] {
            assert!(!music.allows_navigation(&identity, uri), "{uri}");
        }
    }

    #[test]
    fn the_player_page_never_follows_regional_sign_in_hops() {
        let identity = identity();
        assert!(
            !HostContent::Player
                .allows_navigation(&identity, "https://accounts.google.co.id/accounts/SetSID")
        );
    }

    #[test]
    fn locations_drop_queries_and_fragments() {
        assert_eq!(
            redacted_location(
                "https://accounts.google.com/v3/signin/identifier?continue=x&ifkv=y#z"
            ),
            "https://accounts.google.com/v3/signin/identifier"
        );
        assert_eq!(redacted_location("about:blank"), "about:");
        assert_eq!(redacted_location("not a url"), "<invalid>");
    }
}
