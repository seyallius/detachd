//! The HTTP side of the Telegram Bot API: one client, reused for every call, and
//! the mapping of each outcome to a [`DeliveryError`] class.
//!
//! The bot token is part of every request URL, so nothing here keeps a URL.
//! Transport errors are classified without being formatted, since reqwest's
//! messages include the URL. Reply bodies are never copied into errors.

use std::time::Duration;

use reqwest::{Client, Response, StatusCode, redirect, retry};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use super::credentials::BotToken;
use super::settings::ApiEndpoint;
use crate::messaging::DeliveryError;

/// Bounds connecting on its own: a connection that cannot be made sends nothing.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest reply read. Telegram's replies are a few hundred bytes.
const MAX_RESPONSE: usize = 64 * 1024;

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
        self.call("getMe", &json!({})).await.map_err(read_failure)
    }

    pub(super) async fn get_chat(&self, chat_id: i64) -> Result<Chat, DeliveryError> {
        self.call("getChat", &json!({ "chat_id": chat_id }))
            .await
            .map_err(read_failure)
    }

    /// Sends as plain text: no `parse_mode`, so the text is not interpreted.
    pub(super) async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
    ) -> Result<SentMessage, DeliveryError> {
        self.call("sendMessage", &json!({ "chat_id": chat_id, "text": text }))
            .await
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        body: &serde_json::Value,
    ) -> Result<T, DeliveryError> {
        let url = format!("{}/bot{}/{method}", self.endpoint, self.token.expose());
        let payload = serde_json::to_vec(body).map_err(|_| DeliveryError::Rejected {
            reason: format!("{method}: the request could not be encoded"),
        })?;
        let response = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload)
            .send()
            .await
            .map_err(transport)?;
        let status = response.status();
        let reply = read_capped(response).await?;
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

async fn read_capped(mut response: Response) -> Result<Vec<u8>, DeliveryError> {
    let mut reply = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if reply.len() + chunk.len() > MAX_RESPONSE {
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

/// Classifies a reply. `method` names the call in the reason text.
fn classify<T: DeserializeOwned>(
    method: &str,
    status: StatusCode,
    reply: &[u8],
) -> Result<T, DeliveryError> {
    let envelope: Option<Envelope<T>> = serde_json::from_slice(reply).ok();
    if status.is_success() {
        return match envelope {
            Some(Envelope {
                ok: true,
                result: Some(value),
                ..
            }) => Ok(value),
            _ => Err(DeliveryError::Ambiguous {
                reason: format!("{method}: the reply was not understood"),
            }),
        };
    }

    let code = envelope
        .as_ref()
        .and_then(|e| e.error_code)
        .unwrap_or(status.as_u16());
    let retry_after = envelope
        .as_ref()
        .and_then(|e| e.parameters.as_ref())
        .and_then(|p| p.retry_after);
    let described = envelope
        .as_ref()
        .and_then(|e| e.description.as_deref())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let from_telegram = envelope.as_ref().is_some_and(|e| !e.ok);

    Err(match code {
        429 => DeliveryError::RateLimited {
            retry_after: retry_after.map(Duration::from_secs),
        },
        300..=399 => DeliveryError::Paused {
            reason: format!(
                "{method}: the API address redirects; set api_url to its final address"
            ),
        },
        401 | 403 | 404 => DeliveryError::Paused {
            reason: format!(
                "{method}: Telegram refused the request (HTTP {code}); check the bot token, \
                 api_url, and that the bot can message this chat"
            ),
        },
        400 if described.contains("chat not found") => DeliveryError::Paused {
            reason: format!("{method}: the chat was not found; check chat_id"),
        },
        400..=499 => DeliveryError::Rejected {
            reason: format!("{method}: Telegram rejected the request (HTTP {code})"),
        },
        // A Telegram error envelope means the server answered and did not accept.
        500..=599 if from_telegram => DeliveryError::Transient {
            reason: format!("{method}: Telegram server error (HTTP {code})"),
        },
        // A gateway error may come after the request was accepted upstream.
        _ => DeliveryError::Ambiguous {
            reason: format!("{method}: unexpected reply (HTTP {code})"),
        },
    })
}

/// A read-only call has nothing to deliver, so an unknown outcome is only a
/// failed check that can simply be repeated.
fn read_failure(error: DeliveryError) -> DeliveryError {
    match error {
        DeliveryError::Ambiguous { reason } => DeliveryError::Transient { reason },
        other => other,
    }
}
