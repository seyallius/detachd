//! The HTTP side of the Telegram Bot API: one client, reused for every call, and
//! the mapping of each outcome to a [`DeliveryError`] class.
//!
//! The bot token is part of every request URL, so nothing here keeps a URL.
//! Transport errors are classified without being formatted, since reqwest's
//! messages include the URL. Reply bodies are never copied into errors.

use std::time::Duration;

use reqwest::{Client, Response, StatusCode, redirect, retry};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;

use super::{credentials::BotToken, settings::ApiEndpoint};
use crate::messaging::DeliveryError;

/// Bounds connecting on its own: a connection that cannot be made sends nothing.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest reply read. Telegram's replies are a few hundred bytes.
const MAX_RESPONSE: usize = 64 * 1024;
/// Longest update batch read: up to `MAX_BATCH` messages of up to 4096 characters
/// each, plus their metadata.
const MAX_UPDATES: usize = 1024 * 1024;
/// Added to the long-poll wait, so the server's own timeout ends the poll first.
const POLL_MARGIN: Duration = Duration::from_secs(10);

/// The Bot API methods this client calls. Classification depends on the method:
/// a rejection that means "markup" for one method means nothing for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Method {
    GetMe,
    GetChat,
    GetUpdates,
    /// `html` says whether the request asked Telegram to parse HTML.
    SendText {
        html: bool,
    },
    SendRich,
}

impl Method {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::GetMe => "getMe",
            Self::GetChat => "getChat",
            Self::GetUpdates => "getUpdates",
            Self::SendText { .. } => "sendMessage",
            Self::SendRich => "sendRichMessage",
        }
    }
}

/// A Bot API client for one bot on one endpoint. Built once and reused.
pub(super) struct Api {
    client: Client,
    endpoint: String,
    token: BotToken,
}

/// The bot, as `getMe` describes it.
#[derive(Debug, Deserialize)]
pub(super) struct User {
    pub id: u64,
    pub is_bot: bool,
}

/// The chat, as `getChat` describes it.
#[derive(Debug, Deserialize)]
pub(super) struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
}

/// The message, as `sendMessage` describes it.
#[derive(Debug, Deserialize)]
pub(super) struct SentMessage {
    pub message_id: i64,
}

impl Api {
    /// `request_timeout` bounds each whole call, including reading the reply.
    pub(super) fn new(
        endpoint: &ApiEndpoint,
        token: BotToken,
        request_timeout: Duration,
    ) -> Result<Self, DeliveryError> {
        let mut builder = Client::builder()
            // A redirect would resend the token-bearing request elsewhere.
            .redirect(redirect::Policy::none())
            // reqwest retries some failures by itself, which could send a
            // message twice. Retries are decided here, not there.
            .retry(retry::never())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(request_timeout);
        if endpoint.as_str().starts_with("http://") {
            // Plain HTTP is allowed only to loopback (see the settings). Keep
            // environment proxies from seeing the token-bearing URL.
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(|_| DeliveryError::Paused {
            reason: "cannot start the HTTP client".to_owned(),
        })?;
        Ok(Self {
            client,
            endpoint: endpoint.as_str().to_owned(),
            token,
        })
    }

    pub(super) async fn get_me(&self) -> Result<User, DeliveryError> {
        self.call(Method::GetMe, &json!({}))
            .await
            .map_err(read_failure)
    }

    pub(super) async fn get_chat(&self, chat_id: i64) -> Result<Chat, DeliveryError> {
        self.call(Method::GetChat, &json!({ "chat_id": chat_id }))
            .await
            .map_err(read_failure)
    }

    /// Reads updates from `offset`, waiting up to `wait` for the first one. Only
    /// messages are requested. The elements are returned unparsed, so one malformed
    /// update can be told apart from a malformed batch.
    pub(super) async fn get_updates(
        &self,
        offset: i64,
        wait: Duration,
        limit: u8,
    ) -> Result<Vec<serde_json::Value>, DeliveryError> {
        let body = json!({
            "offset": offset,
            "timeout": wait.as_secs(),
            "limit": limit,
            "allowed_updates": ["message"],
        });
        self.call_with(
            Method::GetUpdates,
            &body,
            Some(wait + POLL_MARGIN),
            MAX_UPDATES,
        )
        .await
        .map_err(read_failure)
    }

    /// Sends as plain text: no `parse_mode`, so the text is not interpreted.
    pub(super) async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
    ) -> Result<SentMessage, DeliveryError> {
        self.call(
            Method::SendText { html: false },
            &json!({ "chat_id": chat_id, "text": text }),
        )
        .await
    }

    /// Sends Telegram-compatible HTML: the text is parsed as markup.
    pub(super) async fn send_html(
        &self,
        chat_id: i64,
        text: &str,
    ) -> Result<SentMessage, DeliveryError> {
        self.call(
            Method::SendText { html: true },
            &json!({ "chat_id": chat_id, "text": text, "parse_mode": "HTML" }),
        )
        .await
    }

    /// Sends structured rich blocks: `rich_message` is `{"blocks": [...]}`.
    pub(super) async fn send_rich(
        &self,
        chat_id: i64,
        rich_message: &serde_json::Value,
    ) -> Result<SentMessage, DeliveryError> {
        self.call(
            Method::SendRich,
            &json!({ "chat_id": chat_id, "rich_message": rich_message }),
        )
        .await
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        body: &serde_json::Value,
    ) -> Result<T, DeliveryError> {
        self.call_with(method, body, None, MAX_RESPONSE).await
    }

    /// `timeout` replaces the client's default bound for this call only, and
    /// `cap` bounds the reply that is read.
    async fn call_with<T: DeserializeOwned>(
        &self,
        method: Method,
        body: &serde_json::Value,
        timeout: Option<Duration>,
        cap: usize,
    ) -> Result<T, DeliveryError> {
        let name = method.name();
        let url = format!("{}/bot{}/{name}", self.endpoint, self.token.expose());
        let payload = serde_json::to_vec(body).map_err(|_| DeliveryError::Rejected {
            reason: format!("{name}: the request could not be encoded"),
        })?;
        let mut request = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request.send().await.map_err(transport)?;
        let status = response.status();
        let reply = read_capped(response, cap).await?;
        classify(method, status, &reply)
    }
}

/// Maps a failed request to what happens next. Before the request leaves this
/// machine nothing is delivered; after that the outcome is unknown.
fn transport(error: reqwest::Error) -> DeliveryError {
    if error.is_builder() {
        DeliveryError::Rejected {
            reason: "the request could not be built".to_owned(),
        }
    } else if error.is_connect() {
        DeliveryError::Transient {
            reason: "could not connect to the API address".to_owned(),
        }
    } else if error.is_timeout() {
        DeliveryError::Ambiguous {
            reason: "the request timed out before a reply arrived".to_owned(),
        }
    } else {
        DeliveryError::Ambiguous {
            reason: "the connection failed after the request may have been sent".to_owned(),
        }
    }
}

async fn read_capped(mut response: Response, cap: usize) -> Result<Vec<u8>, DeliveryError> {
    let mut reply = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if reply.len() + chunk.len() > cap {
            return Err(DeliveryError::Ambiguous {
                reason: "the reply was too large to read".to_owned(),
            });
        }
        reply.extend_from_slice(&chunk);
    }
    Ok(reply)
}

/// The fields of the Bot API reply envelope that matter here.
#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<u16>,
    /// Read to recognise one failure. It is never copied into an error.
    description: Option<String>,
    parameters: Option<Parameters>,
}

#[derive(Deserialize)]
struct Parameters {
    retry_after: Option<u64>,
}

/// Classifies a reply. The method names the call and decides which messages
/// mean what: a markup rejection means something only for a send that asked
/// for markup.
///
/// Order matters. Rate limits are numeric and come first. Error envelopes are
/// read by their description next, because Rasagram reports some failures as
/// HTTP 200 with `ok:false`. Only then are status codes read.
fn classify<T: DeserializeOwned>(
    method: Method,
    status: StatusCode,
    reply: &[u8],
) -> Result<T, DeliveryError> {
    let envelope: Option<Envelope<T>> = serde_json::from_slice(reply).ok();
    let name = method.name();
    let from_telegram = envelope.as_ref().is_some_and(|e| !e.ok);
    let code = envelope
        .as_ref()
        .and_then(|e| e.error_code)
        .unwrap_or(status.as_u16());

    if code == 429 {
        let retry_after = envelope
            .as_ref()
            .and_then(|e| e.parameters.as_ref())
            .and_then(|p| p.retry_after);
        return Err(DeliveryError::RateLimited {
            retry_after: retry_after.map(Duration::from_secs),
        });
    }

    if from_telegram {
        let described = envelope
            .as_ref()
            .and_then(|e| e.description.as_deref())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if let Some(error) = semantic(method, &described) {
            return Err(error);
        }
    }

    if status.is_success() {
        return match envelope {
            Some(Envelope {
                ok: true,
                result: Some(value),
                ..
            }) => Ok(value),
            _ => Err(DeliveryError::Ambiguous {
                reason: format!("{name}: the reply was not understood"),
            }),
        };
    }

    Err(match code {
        300..=399 => DeliveryError::Paused {
            reason: format!("{name}: the API address redirects; set api_url to its final address"),
        },
        401 | 403 | 404 => DeliveryError::Paused {
            reason: format!(
                "{name}: Telegram refused the request (HTTP {code}); check the bot token, \
                 api_url, and that the bot can message this chat"
            ),
        },
        400..=499 => DeliveryError::Rejected {
            reason: format!("{name}: Telegram rejected the request (HTTP {code})"),
        },
        // A Telegram error envelope means the server answered and did not accept.
        500..=599 if from_telegram => DeliveryError::Transient {
            reason: format!("{name}: Telegram server error (HTTP {code})"),
        },
        // A gateway error may come after the request was accepted upstream.
        _ => DeliveryError::Ambiguous {
            reason: format!("{name}: unexpected reply (HTTP {code})"),
        },
    })
}

/// Recognises the error descriptions that matter, from an `ok:false` envelope
/// only. Descriptions are matched, never copied into errors. Each match is
/// narrow: a message counts only for the method whose failure it describes.
///
/// `shortcut: substring matching on the description, upgrade to error_code
/// and a stable message code when Telegram documents one for each case.`
fn semantic(method: Method, described: &str) -> Option<DeliveryError> {
    if described.contains("token_invalid") {
        return Some(DeliveryError::Paused {
            reason: format!(
                "{}: Telegram refused the bot token; check the token file",
                method.name()
            ),
        });
    }
    if described.contains("chat not found") {
        return Some(DeliveryError::Paused {
            reason: format!("{}: the chat was not found; check chat_id", method.name()),
        });
    }
    let markup_refused = match method {
        Method::SendRich => {
            (described.contains("rich block type") && described.contains("not supported"))
                || described.contains("html and markdown are not supported")
        }
        Method::SendText { html: true } => [
            "can't parse entities",
            "unsupported start tag",
            "unexpected end tag",
            "can't find end tag",
        ]
        .iter()
        .any(|phrase| described.contains(phrase)),
        Method::SendText { html: false } | Method::GetMe | Method::GetChat | Method::GetUpdates => {
            false
        }
    };
    let too_long = matches!(method, Method::SendRich | Method::SendText { .. })
        && (described.contains("message_too_long") || described.contains("message is too long"));
    if markup_refused || too_long {
        return Some(DeliveryError::Formatting {
            reason: format!(
                "{}: Telegram would not accept this message's format or size",
                method.name()
            ),
        });
    }
    None
}

/// A read-only call has nothing to deliver, so an unknown outcome is only a
/// failed check that can simply be repeated.
fn read_failure(error: DeliveryError) -> DeliveryError {
    match error {
        DeliveryError::Ambiguous { reason } => DeliveryError::Transient { reason },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{DeliveryError, Method, classify};
    use reqwest::StatusCode;

    fn failure(method: Method, status: u16, body: &str) -> DeliveryError {
        classify::<serde_json::Value>(
            method,
            StatusCode::from_u16(status).expect("test status is valid"),
            body.as_bytes(),
        )
        .expect_err("these replies are failures")
    }

    fn kind(error: &DeliveryError) -> &'static str {
        match error {
            DeliveryError::Formatting { .. } => "formatting",
            DeliveryError::RateLimited { .. } => "rate-limited",
            DeliveryError::Transient { .. } => "transient",
            DeliveryError::Ambiguous { .. } => "ambiguous",
            DeliveryError::Rejected { .. } => "rejected",
            DeliveryError::Paused { .. } => "paused",
            DeliveryError::Stale { .. } => "stale",
        }
    }

    const SEND_RICH: Method = Method::SendRich;
    const SEND_TEXT: Method = Method::SendText { html: false };
    const SEND_HTML: Method = Method::SendText { html: true };

    // Replies observed from Rasagram, a Telegram-compatible endpoint, on a test
    // bot in a private chat. Standard Telegram wording is marked where assumed.
    #[test]
    fn rasagram_unknown_rich_block_is_a_formatting_failure() {
        let body = r#"{"ok":false,"error_code":500,"description":"Bad Request: rich block type \"detachd_unknown_probe\" is not supported"}"#;
        assert_eq!(kind(&failure(SEND_RICH, 200, body)), "formatting");
    }

    #[test]
    fn rasagram_raw_markdown_in_rich_message_is_a_formatting_failure() {
        let body = r#"{"ok":false,"error_code":500,"description":"Bad Request: rich_message html and markdown are not supported, use blocks"}"#;
        assert_eq!(kind(&failure(SEND_RICH, 200, body)), "formatting");
    }

    #[test]
    fn rasagram_message_too_long_is_a_formatting_failure_for_both_send_shapes() {
        let body = r#"{"ok":false,"error_code":400,"description":"MESSAGE_TOO_LONG"}"#;
        assert_eq!(kind(&failure(SEND_RICH, 200, body)), "formatting");
        assert_eq!(kind(&failure(SEND_TEXT, 200, body)), "formatting");
    }

    #[test]
    fn standard_message_too_long_is_a_formatting_failure() {
        // Assumed wording for official Telegram; not found in tdlib source.
        let body =
            r#"{"ok":false,"error_code":400,"description":"Bad Request: message is too long"}"#;
        assert_eq!(kind(&failure(SEND_TEXT, 400, body)), "formatting");
    }

    #[test]
    fn token_invalid_pauses_even_when_wrapped_in_http_200_and_code_500() {
        let body = r#"{"ok":false,"error_code":500,"description":"rpc error: code = Code(400) desc = TOKEN_INVALID"}"#;
        assert_eq!(kind(&failure(Method::GetMe, 200, body)), "paused");
        assert_eq!(kind(&failure(SEND_RICH, 200, body)), "paused");
    }

    #[test]
    fn a_non_json_not_found_stays_paused() {
        assert_eq!(kind(&failure(SEND_RICH, 404, "Not Found")), "paused");
    }

    #[test]
    fn an_unrecognised_telegram_error_in_a_success_status_is_ambiguous() {
        let body = r#"{"ok":false,"error_code":500,"description":"rpc error: code = Unknown"}"#;
        assert_eq!(kind(&failure(SEND_RICH, 200, body)), "ambiguous");
    }

    #[test]
    fn a_server_error_envelope_stays_transient() {
        let body = r#"{"ok":false,"error_code":500,"description":"Internal Server Error"}"#;
        assert_eq!(kind(&failure(SEND_TEXT, 500, body)), "transient");
    }

    #[test]
    fn parse_failures_are_formatting_only_for_html_sends() {
        let body = r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities: Can't find end tag corresponding to start tag \"b\""}"#;
        assert_eq!(kind(&failure(SEND_HTML, 400, body)), "formatting");
        assert_eq!(kind(&failure(SEND_TEXT, 400, body)), "rejected");
        let unsupported = r#"{"ok":false,"error_code":400,"description":"Bad Request: Unsupported start tag \"h1\""}"#;
        assert_eq!(kind(&failure(SEND_HTML, 400, unsupported)), "formatting");
    }

    #[test]
    fn rich_wording_does_not_apply_to_text_sends() {
        let body = r#"{"ok":false,"error_code":500,"description":"Bad Request: rich block type \"x\" is not supported"}"#;
        assert_ne!(kind(&failure(SEND_TEXT, 200, body)), "formatting");
    }

    #[test]
    fn chat_not_found_pauses() {
        let body = r#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#;
        assert_eq!(kind(&failure(SEND_TEXT, 400, body)), "paused");
    }

    #[test]
    fn rate_limiting_is_checked_before_message_wording() {
        let body = r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 3","parameters":{"retry_after":3}}"#;
        assert_eq!(kind(&failure(SEND_RICH, 429, body)), "rate-limited");
    }
}
