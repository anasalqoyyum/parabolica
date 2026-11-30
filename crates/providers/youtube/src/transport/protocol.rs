//! The typed messages between the native host and the player page.
//!
//! Host-to-page commands are the only things the host can ask of the page: there is no script
//! evaluation or navigation command. Page-to-host messages are parsed strictly; anything that is
//! oversized, malformed or not one of the known events is rejected.

use std::fmt;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use url::Url;

use crate::playback::{Generation, PlayerError, PlayerState};

/// Upper bound on a page message. Real messages are under 200 bytes.
pub const MAX_PAGE_MESSAGE_BYTES: usize = 4096;

/// A YouTube video ID: 11 characters from the URL-safe base64 alphabet.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct VideoId(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a YouTube video ID")]
pub struct InvalidVideoId;

impl VideoId {
    pub fn parse(value: &str) -> Result<Self, InvalidVideoId> {
        let valid = value.len() == 11
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        if valid {
            Ok(Self(value.to_owned()))
        } else {
            Err(InvalidVideoId)
        }
    }

    /// A video ID, or the ID in an `https` YouTube or YouTube Music watch link or a `youtu.be`
    /// short link. Surrounding whitespace is ignored.
    pub fn from_input(input: &str) -> Result<Self, InvalidVideoId> {
        let input = input.trim();
        if let Ok(id) = Self::parse(input) {
            return Ok(id);
        }
        let url = Url::parse(input).map_err(|_| InvalidVideoId)?;
        if url.scheme() != "https" {
            return Err(InvalidVideoId);
        }
        let id = match url.host_str() {
            Some("youtu.be") => url.path().trim_start_matches('/').to_owned(),
            Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com")
                if url.path() == "/watch" =>
            {
                url.query_pairs()
                    .find(|(key, _)| key == "v")
                    .map(|(_, value)| value.into_owned())
                    .ok_or(InvalidVideoId)?
            }
            _ => return Err(InvalidVideoId),
        };
        Self::parse(&id)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for VideoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("VideoId").field(&self.0).finish()
    }
}

impl fmt::Display for VideoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the host asks the player page to do.
#[derive(Debug, Clone, PartialEq)]
pub enum HostCommand {
    /// Loads `video` and starts playback. Starts a new generation.
    Load {
        video: VideoId,
        start: Duration,
    },
    /// Loads `video` paused at `start`. Starts a new generation.
    Cue {
        video: VideoId,
        start: Duration,
    },
    Play,
    Pause,
    Seek(Duration),
    Stop,
}

/// A command as the host posts it: the item generation it applies to and its sequence number,
/// which increases with every command the host posts. The page reports the sequence of the last
/// command it handled in each message.
#[derive(Debug, Clone, PartialEq)]
pub struct HostMessage {
    pub generation: Generation,
    pub sequence: u64,
    pub command: HostCommand,
}

impl HostMessage {
    /// The JSON the host posts to the page. The page ignores non-loading commands whose
    /// generation is not its current one.
    pub fn to_json(&self) -> String {
        let generation = self.generation.get();
        let sequence = self.sequence;
        match &self.command {
            HostCommand::Load { video, start } => json!({
                "generation": generation,
                "sequence": sequence,
                "command": "load",
                "videoId": video.as_str(),
                "startSeconds": start.as_secs_f64(),
            }),
            HostCommand::Cue { video, start } => json!({
                "generation": generation,
                "sequence": sequence,
                "command": "cue",
                "videoId": video.as_str(),
                "startSeconds": start.as_secs_f64(),
            }),
            HostCommand::Play => {
                json!({ "generation": generation, "sequence": sequence, "command": "play" })
            }
            HostCommand::Pause => {
                json!({ "generation": generation, "sequence": sequence, "command": "pause" })
            }
            HostCommand::Seek(position) => json!({
                "generation": generation,
                "sequence": sequence,
                "command": "seek",
                "seconds": position.as_secs_f64(),
            }),
            HostCommand::Stop => {
                json!({ "generation": generation, "sequence": sequence, "command": "stop" })
            }
        }
        .to_string()
    }
}

/// A validated message from the player page.
#[derive(Debug, Clone, PartialEq)]
pub struct PageMessage {
    pub generation: Generation,
    /// The sequence of the last command the page handled, or 0 before its first command.
    pub handled: u64,
    pub event: PageEvent,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PageEvent {
    /// The player finished loading and accepts commands.
    Ready,
    State {
        state: PlayerState,
        position: Duration,
        duration: Duration,
    },
    /// Periodic position while playing.
    Progress {
        position: Duration,
        duration: Duration,
    },
    Error(PlayerError),
    /// The IFrame API script did not load.
    ApiUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    #[error("the message has {0} bytes; the limit is {MAX_PAGE_MESSAGE_BYTES}")]
    TooLarge(usize),
    #[error("the message is not a known player event")]
    Malformed,
    #[error("the message carries an invalid time value")]
    InvalidTime,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "camelCase", deny_unknown_fields)]
enum RawMessage {
    Ready {
        generation: u64,
        handled: u64,
    },
    State {
        generation: u64,
        handled: u64,
        state: RawState,
        position: f64,
        duration: f64,
    },
    Progress {
        generation: u64,
        handled: u64,
        position: f64,
        duration: f64,
    },
    Error {
        generation: u64,
        handled: u64,
        code: i64,
    },
    ApiUnavailable {
        generation: u64,
        handled: u64,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum RawState {
    Unstarted,
    Ended,
    Playing,
    Paused,
    Buffering,
    Cued,
}

impl From<RawState> for PlayerState {
    fn from(state: RawState) -> Self {
        match state {
            RawState::Unstarted => Self::Unstarted,
            RawState::Ended => Self::Ended,
            RawState::Playing => Self::Playing,
            RawState::Paused => Self::Paused,
            RawState::Buffering => Self::Buffering,
            RawState::Cued => Self::Cued,
        }
    }
}

fn time(seconds: f64) -> Result<Duration, ProtocolError> {
    Duration::try_from_secs_f64(seconds).map_err(|_| ProtocolError::InvalidTime)
}

/// Parses the JSON of one web message from the player page.
pub fn parse_page_message(json: &str) -> Result<PageMessage, ProtocolError> {
    if json.len() > MAX_PAGE_MESSAGE_BYTES {
        return Err(ProtocolError::TooLarge(json.len()));
    }
    let raw: RawMessage = serde_json::from_str(json).map_err(|_| ProtocolError::Malformed)?;
    let (generation, handled, event) = match raw {
        RawMessage::Ready {
            generation,
            handled,
        } => (generation, handled, PageEvent::Ready),
        RawMessage::State {
            generation,
            handled,
            state,
            position,
            duration,
        } => (
            generation,
            handled,
            PageEvent::State {
                state: state.into(),
                position: time(position)?,
                duration: time(duration)?,
            },
        ),
        RawMessage::Progress {
            generation,
            handled,
            position,
            duration,
        } => (
            generation,
            handled,
            PageEvent::Progress {
                position: time(position)?,
                duration: time(duration)?,
            },
        ),
        RawMessage::Error {
            generation,
            handled,
            code,
        } => (
            generation,
            handled,
            PageEvent::Error(PlayerError::from_code(code)),
        ),
        RawMessage::ApiUnavailable {
            generation,
            handled,
        } => (generation, handled, PageEvent::ApiUnavailable),
    };
    Ok(PageMessage {
        generation: Generation::new(generation),
        handled,
        event,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video() -> VideoId {
        VideoId::parse("M7lc1UVf-VE").expect("valid ID")
    }

    #[test]
    fn video_ids_are_read_from_ids_and_watch_links() {
        for input in [
            "M7lc1UVf-VE",
            "  M7lc1UVf-VE\n",
            "https://music.youtube.com/watch?v=M7lc1UVf-VE&list=RDAMVM",
            "https://www.youtube.com/watch?v=M7lc1UVf-VE&t=30s",
            "https://youtube.com/watch?feature=share&v=M7lc1UVf-VE",
            "https://m.youtube.com/watch?v=M7lc1UVf-VE",
            "https://youtu.be/M7lc1UVf-VE?si=abc",
        ] {
            assert_eq!(VideoId::from_input(input), Ok(video()), "{input}");
        }
        for input in [
            "",
            "M7lc1UVf-V",
            "http://www.youtube.com/watch?v=M7lc1UVf-VE",
            "https://www.youtube.com/embed/M7lc1UVf-VE",
            "https://www.youtube.com/watch?list=abc",
            "https://www.youtube.com/watch?v=M7lc1UVf-VE1",
            "https://youtube.com.evil.example/watch?v=M7lc1UVf-VE",
            "https://youtu.be/",
            "javascript:alert(1)",
        ] {
            assert_eq!(VideoId::from_input(input), Err(InvalidVideoId), "{input}");
        }
    }

    #[test]
    fn video_ids_are_eleven_url_safe_characters() {
        assert!(VideoId::parse("M7lc1UVf-VE").is_ok());
        assert!(VideoId::parse("abc_DEF-123").is_ok());
        for invalid in [
            "",
            "M7lc1UVf-V",
            "M7lc1UVf-VEx",
            "M7lc1UVf VE",
            "M7lc1UVf\"VE",
            "M7lc1UVf/VE",
        ] {
            assert_eq!(VideoId::parse(invalid), Err(InvalidVideoId), "{invalid:?}");
        }
    }

    #[test]
    fn commands_serialize_to_the_page_protocol() {
        let json = |command: HostCommand| -> serde_json::Value {
            let message = HostMessage {
                generation: Generation::new(7),
                sequence: 12,
                command,
            };
            serde_json::from_str(&message.to_json()).unwrap()
        };
        assert_eq!(
            json(HostCommand::Load {
                video: video(),
                start: Duration::from_millis(1500),
            }),
            json!({
                "generation": 7,
                "sequence": 12,
                "command": "load",
                "videoId": "M7lc1UVf-VE",
                "startSeconds": 1.5
            })
        );
        assert_eq!(
            json(HostCommand::Seek(Duration::from_secs(30))),
            json!({"generation": 7, "sequence": 12, "command": "seek", "seconds": 30.0})
        );
        for (command, name) in [
            (HostCommand::Play, "play"),
            (HostCommand::Pause, "pause"),
            (HostCommand::Stop, "stop"),
        ] {
            assert_eq!(
                json(command),
                json!({"generation": 7, "sequence": 12, "command": name})
            );
        }
    }

    #[test]
    fn parses_known_page_events() {
        assert_eq!(
            parse_page_message(r#"{"generation":0,"handled":0,"event":"ready"}"#),
            Ok(PageMessage {
                generation: Generation::new(0),
                handled: 0,
                event: PageEvent::Ready
            })
        );
        assert_eq!(
            parse_page_message(
                r#"{"generation":3,"handled":9,"event":"state","state":"playing","position":1.25,"duration":635.5}"#
            ),
            Ok(PageMessage {
                generation: Generation::new(3),
                handled: 9,
                event: PageEvent::State {
                    state: PlayerState::Playing,
                    position: Duration::from_millis(1250),
                    duration: Duration::from_millis(635_500),
                }
            })
        );
        assert_eq!(
            parse_page_message(r#"{"generation":3,"handled":9,"event":"error","code":153}"#)
                .unwrap()
                .event,
            PageEvent::Error(PlayerError::MissingEmbedderIdentity)
        );
        assert_eq!(
            parse_page_message(r#"{"generation":1,"handled":0,"event":"apiUnavailable"}"#)
                .unwrap()
                .event,
            PageEvent::ApiUnavailable
        );
    }

    #[test]
    fn rejects_unknown_malformed_and_oversized_messages() {
        for message in [
            "",
            "null",
            "\"ready\"",
            r#"{"event":"ready","handled":0}"#,
            r#"{"generation":1,"event":"ready"}"#,
            r#"{"generation":-1,"handled":0,"event":"ready"}"#,
            r#"{"generation":1,"handled":-1,"event":"ready"}"#,
            r#"{"generation":1,"handled":0,"event":"eval","code":"alert(1)"}"#,
            r#"{"generation":1,"handled":0,"event":"ready","cookie":"SID=x"}"#,
            r#"{"generation":1,"handled":0,"event":"state","state":"rewinding","position":0,"duration":0}"#,
            r#"{"generation":1,"handled":0,"event":"progress","position":"1","duration":0}"#,
            r#"{"generation":1,"handled":0,"event":"error","code":1.5}"#,
        ] {
            assert_eq!(
                parse_page_message(message),
                Err(ProtocolError::Malformed),
                "{message}"
            );
        }

        assert_eq!(
            parse_page_message(
                r#"{"generation":1,"handled":0,"event":"progress","position":-1,"duration":0}"#
            ),
            Err(ProtocolError::InvalidTime)
        );
        assert_eq!(
            parse_page_message(
                r#"{"generation":1,"handled":0,"event":"progress","position":1e400,"duration":0}"#
            ),
            Err(ProtocolError::Malformed),
            "serde_json rejects out-of-range floats"
        );

        let padded = format!(
            r#"{{"generation":1,"handled":0,"event":"ready"}}{}"#,
            " ".repeat(MAX_PAGE_MESSAGE_BYTES)
        );
        assert_eq!(
            parse_page_message(&padded),
            Err(ProtocolError::TooLarge(padded.len()))
        );
    }
}
