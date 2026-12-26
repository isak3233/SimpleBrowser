use std::fmt;

/// Errors returned by [`crate::TwitchClient`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchError {
    /// Channel or user does not exist.
    NotFound,
    /// Channel exists but is not currently live.
    Offline,
    /// Transport, DNS, TLS, timeout, or connection error.
    Network(String),
    /// Content is restricted (geoblocked, subscriber-only, unauthorized, etc.).
    Restricted(String),
    /// Unexpected HTTP status, malformed JSON/playlist, or size limit exceeded.
    Protocol(String),
}

impl TwitchError {
    /// Short Swedish message suitable for displaying in the UI.
    pub fn user_message_sv(&self) -> String {
        match self {
            TwitchError::NotFound => "Kanalen hittades inte.".to_string(),
            TwitchError::Offline => "Kanalen är offline.".to_string(),
            TwitchError::Network(_) => "Nätverksfel. Kontrollera anslutningen.".to_string(),
            TwitchError::Restricted(_) => {
                "Sändningen är begränsad och kan inte spelas upp här.".to_string()
            }
            TwitchError::Protocol(_) => "Oväntat svar från Twitch.".to_string(),
        }
    }
}

impl fmt::Display for TwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TwitchError::NotFound => write!(f, "not found"),
            TwitchError::Offline => write!(f, "channel offline"),
            TwitchError::Network(msg) => write!(f, "network error: {msg}"),
            TwitchError::Restricted(msg) => write!(f, "restricted: {msg}"),
            TwitchError::Protocol(msg) => write!(f, "protocol error: {msg}"),
        }
    }
}

impl std::error::Error for TwitchError {}
