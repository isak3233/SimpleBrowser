//! Where the account API lives: Twitch, or for tests a server on this computer.

use crate::auth::{self, AuthError, Tokens, Validated};
use crate::client::TwitchClient;
use crate::error::TwitchError;
use crate::helix::{self, HelixClient};
use crate::web_session::WebAuth;

/// The base addresses of OAuth and Helix. There are only two ways to get one, so a token can
/// never be sent anywhere but to Twitch or to `127.0.0.1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    oauth: String,
    helix: String,
    gql: String,
}

impl Endpoints {
    pub fn twitch() -> Self {
        Self {
            oauth: auth::OAUTH_BASE.to_string(),
            helix: helix::HELIX_BASE.to_string(),
            gql: "https://gql.twitch.tv/gql".to_string(),
        }
    }

    /// `origin` must be exactly `http://127.0.0.1:<port>`.
    pub fn loopback(origin: &str) -> Option<Self> {
        let port = origin.strip_prefix("http://127.0.0.1:")?;
        let valid = !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p != 0);
        valid.then(|| Self {
            oauth: format!("{origin}/oauth2"),
            helix: format!("{origin}/helix"),
            gql: format!("{origin}/gql"),
        })
    }

    /// A `TwitchClient` configured for these endpoints and authenticated with a web session.
    pub fn web_client(&self, auth: WebAuth) -> TwitchClient {
        let client = TwitchClient::with_gql_url(self.gql.clone());
        client.set_web_auth(Some(auth));
        client
    }

    /// The page a user is sent to for logging in.
    pub fn authorize_endpoint(&self) -> String {
        format!("{}/authorize", self.oauth)
    }

    pub fn validate(&self, access: &str) -> Result<Validated, AuthError> {
        auth::validate_inner(&self.oauth, access)
    }

    pub fn revoke(&self, client_id: &str, access: &str) -> Result<(), TwitchError> {
        auth::revoke_inner(&self.oauth, client_id, access)
    }

    /// A Helix client for a token that cannot be renewed (implicit grant).
    pub fn implicit_client(
        &self,
        client_id: String,
        access: String,
        expires_at_unix: i64,
        user_id: String,
    ) -> HelixClient {
        let tokens = Tokens {
            access,
            refresh: String::new(),
            expires_at_unix,
            scopes: Vec::new(),
        };
        HelixClient::with_bases(
            self.helix.clone(),
            self.oauth.clone(),
            client_id,
            tokens,
            user_id,
            Box::new(|_| {}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_twitch_or_this_computer() {
        assert_eq!(
            Endpoints::twitch().authorize_endpoint(),
            "https://id.twitch.tv/oauth2/authorize"
        );
        assert_eq!(
            Endpoints::loopback("http://127.0.0.1:8080")
                .unwrap()
                .authorize_endpoint(),
            "http://127.0.0.1:8080/oauth2/authorize"
        );
        for bad in [
            "http://127.0.0.1",
            "http://127.0.0.1:",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:80/",
            "http://127.0.0.1:80@evil.example",
            "http://127.0.0.1:80.evil.example",
            "https://127.0.0.1:80",
            "http://localhost:80",
            "http://evil.example:80",
        ] {
            assert_eq!(Endpoints::loopback(bad), None, "{bad}");
        }
    }
}
