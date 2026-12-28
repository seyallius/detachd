//! The `[telegram]` configuration table: where to send and in what format.
//!
//! The bot token is not here. It is a secret and lives in its own file; see
//! [`super::credentials`].

use serde::{Deserialize, Serialize};
use url::Url;

/// Why an API address was refused. Messages never repeat the address, since it
/// may contain credentials.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EndpointError {
    #[error(
        "the API URL must start with https:// (http:// is allowed only for localhost, 127.0.0.1 or [::1])"
    )]
    Scheme,
    #[error("the API URL must not contain a user name or password")]
    Credentials,
    #[error("the API URL must not contain a query or fragment")]
    QueryOrFragment,
    #[error("the API URL must not contain spaces, control characters or backslashes")]
    Characters,
    #[error("the API URL must be an absolute https:// address with a valid host and port")]
    Invalid,
    #[error("the API URL must end at the host or a path prefix; the bot token is added by Detachd")]
    Path,
}

/// The base address of a Bot API, normalized. Validated: `https`, or `http` to a
/// loopback address for isolated testing, with no credentials, query or fragment.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ApiEndpoint(String);

impl ApiEndpoint {
    /// The normalized address, without a trailing slash.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ApiEndpoint {
    type Error = EndpointError;

    fn try_from(text: String) -> Result<Self, EndpointError> {
        // Checked before parsing: the parser drops tabs and newlines silently and
        // reads backslashes as slashes, so the address would not be the one written.
        if text
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
        {
            return Err(EndpointError::Characters);
        }
        let url = Url::parse(&text).map_err(|_| EndpointError::Invalid)?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(EndpointError::Credentials);
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(EndpointError::QueryOrFragment);
        }
        let host = url.host_str().ok_or(EndpointError::Invalid)?;
        match url.scheme() {
            "https" => {}
            "http" if matches!(host, "localhost" | "127.0.0.1" | "[::1]") => {}
            _ => return Err(EndpointError::Scheme),
        }
        // A colon in the path is how a pasted `/bot<token>` URL would look.
        if url.path().contains(':') {
            return Err(EndpointError::Path);
        }
        // The parser lowercases the scheme and host and drops default ports. Path
        // case is kept: it can matter to the server.
        let port = url
            .port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        let path = url.path().trim_end_matches('/');
        Ok(Self(format!("{}://{host}{port}{path}", url.scheme())))
    }
}

/// A private chat's id. Telegram gives private chats positive ids; groups and
/// channels are negative and are not supported in v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "i64")]
pub struct ChatId(i64);

/// The configured chat is not a private chat.
#[derive(Debug, thiserror::Error)]
#[error(
    "chat_id must be the positive id of your private chat with the bot; groups and channels are not supported yet"
)]
pub struct NotPrivateChat;

impl TryFrom<i64> for ChatId {
    type Error = NotPrivateChat;

    fn try_from(id: i64) -> Result<Self, NotPrivateChat> {
        if id > 0 {
            Ok(Self(id))
        } else {
            Err(NotPrivateChat)
        }
    }
}

impl ChatId {
    pub fn get(self) -> i64 {
        self.0
    }
}

/// How Markdown is sent: see the rendering checkpoint for what each mode does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Auto,
    Rich,
    Html,
    Plain,
}

/// The `[telegram]` table. Its presence turns messaging on.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramSettings {
    /// Required, with no default. A default would send a Telegram-compatible
    /// service's token to Telegram's own servers if the line were left out.
    pub api_url: ApiEndpoint,
    /// Required: the owner's private chat.
    pub chat_id: ChatId,
    #[serde(default)]
    pub format: Format,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(text: &str) -> Result<ApiEndpoint, EndpointError> {
        ApiEndpoint::try_from(text.to_owned())
    }

    #[test]
    fn normalizes_equivalent_addresses_and_keeps_meaningful_paths() {
        for (given, kept) in [
            ("https://api.telegram.org", "https://api.telegram.org"),
            ("HTTPS://API.Telegram.ORG:443/", "https://api.telegram.org"),
            ("https://rasagram.example/", "https://rasagram.example"),
            (
                "https://rasagram.example:8443/api/",
                "https://rasagram.example:8443/api",
            ),
            (
                "https://rasagram.example/API/",
                "https://rasagram.example/API",
            ),
            ("https://[2001:db8::1]:8443", "https://[2001:db8::1]:8443"),
            ("http://127.0.0.1:8081", "http://127.0.0.1:8081"),
            ("http://LOCALHOST:80/", "http://localhost"),
            ("http://[::1]:8081", "http://[::1]:8081"),
        ] {
            assert_eq!(endpoint(given).unwrap().as_str(), kept, "{given}");
        }
    }

    #[test]
    fn refuses_unsafe_or_ambiguous_endpoints() {
        let cases = [
            ("http://rasagram.example", EndpointError::Scheme),
            ("http://localhost.evil.example", EndpointError::Scheme),
            ("http://127.0.0.1.evil.example", EndpointError::Scheme),
            ("ftp://rasagram.example", EndpointError::Scheme),
            ("rasagram.example", EndpointError::Invalid),
            ("https://", EndpointError::Invalid),
            ("https://:443", EndpointError::Invalid),
            ("https://host:99999", EndpointError::Invalid),
            ("https://[::1", EndpointError::Invalid),
            ("https://user:secret@host", EndpointError::Credentials),
            ("https://user@host", EndpointError::Credentials),
            ("https://host?token=1", EndpointError::QueryOrFragment),
            ("https://host?", EndpointError::QueryOrFragment),
            ("https://host/#", EndpointError::QueryOrFragment),
            ("https://host with space", EndpointError::Characters),
            ("https://host\n", EndpointError::Characters),
            ("https://host\\@evil.example", EndpointError::Characters),
            ("https://host/bot123:secret", EndpointError::Path),
        ];
        for (given, expected) in cases {
            assert_eq!(endpoint(given), Err(expected), "{given}");
        }
    }

    #[test]
    fn errors_do_not_repeat_the_address() {
        let message = endpoint("https://user:secret@host")
            .unwrap_err()
            .to_string();
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn chats_must_be_private() {
        assert_eq!(ChatId::try_from(123_456_789).unwrap().get(), 123_456_789);
        assert!(ChatId::try_from(0).is_err());
        assert!(ChatId::try_from(-1_001_234_567_890).is_err());
    }
}
