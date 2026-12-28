//! The `[telegram]` configuration table: where to send and in what format.
//!
//! The bot token is not here. It is a secret and lives in its own file; see
//! [`super::credentials`].

use serde::Deserialize;

/// Telegram's public Bot API.
const OFFICIAL: &str = "https://api.telegram.org";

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
    #[error("the API URL must not contain spaces or control characters")]
    Characters,
    #[error("the API URL has an invalid host or port")]
    Host,
    #[error(
        "the API URL must end at the host or a path prefix; the bot token is added by Detachd"
    )]
    Path,
}

/// The base address of a Bot API. Validated: `https`, or `http` to a loopback
/// address for isolated testing, with no credentials, query or fragment.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ApiEndpoint(String);

impl ApiEndpoint {
    /// Telegram's own endpoint.
    pub fn official() -> Self {
        // Built directly: this constant satisfies every rule that `try_from` checks.
        Self(OFFICIAL.to_owned())
    }

    /// The normalized address, without a trailing slash.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ApiEndpoint {
    type Error = EndpointError;

    fn try_from(text: String) -> Result<Self, EndpointError> {
        if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(EndpointError::Characters);
        }
        if text.contains(['?', '#']) {
            return Err(EndpointError::QueryOrFragment);
        }
        let (scheme, rest) = text.split_once("://").ok_or(EndpointError::Scheme)?;
        let authority = rest.split('/').next().unwrap_or_default();
        if authority.contains('@') {
            return Err(EndpointError::Credentials);
        }
        // A colon in the path is how a pasted `/bot<token>` URL would look.
        if rest.split_once('/').is_some_and(|(_, path)| path.contains(':')) {
            return Err(EndpointError::Path);
        }
        let host = host_of(authority)?;
        match scheme {
            "https" => {}
            "http" if is_loopback(host) => {}
            _ => return Err(EndpointError::Scheme),
        }
        Ok(Self(text.trim_end_matches('/').to_owned()))
    }
}

/// The host of `authority` (`host`, `host:port` or `[ipv6]:port`), checked to
/// use only characters that every URL parser reads the same way.
fn host_of(authority: &str) -> Result<&str, EndpointError> {
    let (host, port) = if authority.starts_with('[') {
        let end = authority.find(']').ok_or(EndpointError::Host)?;
        let (host, rest) = authority.split_at(end + 1);
        let port = match rest {
            "" => None,
            _ => Some(rest.strip_prefix(':').ok_or(EndpointError::Host)?),
        };
        (host, port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let valid_host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(ip) => {
            !ip.is_empty()
                && ip
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        }
        None => {
            !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        }
    };
    let valid_port = port.is_none_or(|p| {
        !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()
    });
    if valid_host && valid_port {
        Ok(host)
    } else {
        Err(EndpointError::Host)
    }
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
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
        if id > 0 { Ok(Self(id)) } else { Err(NotPrivateChat) }
    }
}

impl ChatId {
    pub fn get(self) -> i64 {
        self.0
    }
}

/// How Markdown is sent: see the rendering checkpoint for what each mode does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Auto,
    Rich,
    Html,
    Plain,
}

/// The `[telegram]` table. Its presence turns messaging on.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramSettings {
    /// Defaults to Telegram's own endpoint. A Telegram-compatible service is
    /// set explicitly, never guessed.
    #[serde(default = "ApiEndpoint::official")]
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
    fn the_official_endpoint_is_valid() {
        assert_eq!(ApiEndpoint::official().as_str(), "https://api.telegram.org");
        assert!(endpoint(OFFICIAL).is_ok());
    }

    #[test]
    fn accepts_https_prefixes_and_loopback_for_testing() {
        for (given, kept) in [
            ("https://rasagram.example", "https://rasagram.example"),
            ("https://rasagram.example/", "https://rasagram.example"),
            ("https://rasagram.example:8443/api/", "https://rasagram.example:8443/api"),
            ("https://[2001:db8::1]:8443", "https://[2001:db8::1]:8443"),
            ("http://127.0.0.1:8081", "http://127.0.0.1:8081"),
            ("http://localhost", "http://localhost"),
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
            ("rasagram.example", EndpointError::Scheme),
            ("https://", EndpointError::Host),
            ("https://:443", EndpointError::Host),
            ("https://host:", EndpointError::Host),
            ("https://host:99999", EndpointError::Host),
            ("https://host:+443", EndpointError::Host),
            ("https://[::1", EndpointError::Host),
            ("https://host\\@evil.example", EndpointError::Credentials),
            ("https://user:secret@host", EndpointError::Credentials),
            ("https://host?token=1", EndpointError::QueryOrFragment),
            ("https://host/#", EndpointError::QueryOrFragment),
            ("https://host with space", EndpointError::Characters),
            ("https://host\n", EndpointError::Characters),
            ("https://host/bot123:secret", EndpointError::Path),
        ];
        for (given, expected) in cases {
            assert_eq!(endpoint(given), Err(expected), "{given}");
        }
    }

    #[test]
    fn errors_do_not_repeat_the_address() {
        let message = endpoint("https://user:secret@host").unwrap_err().to_string();
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn chats_must_be_private() {
        assert_eq!(ChatId::try_from(123_456_789).unwrap().get(), 123_456_789);
        assert!(ChatId::try_from(0).is_err());
        assert!(ChatId::try_from(-1_001_234_567_890).is_err());
    }
}
