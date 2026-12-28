//! The Telegram Bot API adapter. Telegram-compatible services that speak the same
//! API, such as Rasagram, use it with a different endpoint.

// The delivery path calls the HTML and rich sends from the next commit; until then only tests do.
#[cfg_attr(not(test), allow(dead_code))]
mod client;
pub mod credentials;
// Delivery uses the renderers from checkpoint 4; until then only the tests call them.
#[cfg_attr(not(test), allow(dead_code))]
mod render;
pub mod settings;
#[cfg(test)]
mod tests;

use std::time::Duration;

use client::Api;
use credentials::BotToken;
use settings::{ApiEndpoint, ChatId, TelegramSettings};

use crate::{
    domain::{ConversationId, DomainError, MessageId, ProviderInstanceId},
    messaging::{Delivered, DeliveryError, Markdown, MessagingProvider},
};

/// Longest plain-text message sent as one message. This is an engineering
/// budget; splitting a longer one is not implemented, so it is refused, never cut.
const PLAIN_TEXT_LIMIT: usize = 4096;

/// Bounds each request to the API, including reading the reply.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// The provider instance of one bot on one endpoint. It is part of every stored
/// message association, so it is built from the endpoint and the bot's numeric
/// id only: rotating the secret keeps it, while another bot or endpoint gets its
/// own.
pub fn instance_id(endpoint: &ApiEndpoint, bot_id: u64) -> Result<ProviderInstanceId, DomainError> {
    ProviderInstanceId::new(format!("telegram:{}#{bot_id}", endpoint.as_str()))
}

/// Why the bot or the destination could not be verified. Reasons are fixed
/// texts; nothing from a reply is included.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("cannot confirm the bot identity: {0}")]
    Identity(DeliveryError),
    #[error("the account at api_url is not a bot")]
    NotABot,
    #[error(
        "the token belongs to bot {token_bot}, but the API reports bot {reported_bot}; check the token and api_url"
    )]
    BotMismatch { token_bot: u64, reported_bot: u64 },
    #[error("cannot verify the destination: {0}")]
    Destination(DeliveryError),
    #[error(
        "the chat {chat} is not your private chat with this bot; use the id of your private chat"
    )]
    NotPrivate { chat: i64 },
    #[error("the API reported a different chat than chat_id {chat}")]
    ChatMismatch { chat: i64 },
    #[error(transparent)]
    Domain(#[from] DomainError),
}

/// A Telegram provider for one bot and one private chat. It exists only after
/// the bot's identity and the chat have been checked, so nothing is sent to an
/// unverified destination.
pub struct TelegramProvider {
    api: Api,
    instance: ProviderInstanceId,
    chat: ChatId,
    conversation: ConversationId,
}

impl TelegramProvider {
    /// Checks the bot behind `token` and the configured chat, with one read-only
    /// request each. Nothing is sent.
    pub async fn connect(
        settings: &TelegramSettings,
        token: BotToken,
    ) -> Result<Self, ConnectError> {
        Self::connect_within(settings, token, REQUEST_TIMEOUT).await
    }

    async fn connect_within(
        settings: &TelegramSettings,
        token: BotToken,
        request_timeout: Duration,
    ) -> Result<Self, ConnectError> {
        let token_bot = token.bot_id();
        let api =
            Api::new(&settings.api_url, token, request_timeout).map_err(ConnectError::Identity)?;

        let me = api.get_me().await.map_err(ConnectError::Identity)?;
        if !me.is_bot {
            return Err(ConnectError::NotABot);
        }
        if me.id != token_bot {
            return Err(ConnectError::BotMismatch {
                token_bot,
                reported_bot: me.id,
            });
        }

        let chat_id = settings.chat_id.get();
        let chat = api
            .get_chat(chat_id)
            .await
            .map_err(ConnectError::Destination)?;
        if chat.id != chat_id {
            return Err(ConnectError::ChatMismatch { chat: chat_id });
        }
        if chat.kind != "private" {
            return Err(ConnectError::NotPrivate { chat: chat_id });
        }

        Ok(Self {
            api,
            instance: instance_id(&settings.api_url, me.id)?,
            chat: settings.chat_id,
            conversation: ConversationId::new(chat_id.to_string())?,
        })
    }

    /// The one conversation this provider sends to: the verified private chat.
    pub fn conversation(&self) -> &ConversationId {
        &self.conversation
    }
}

impl MessagingProvider for TelegramProvider {
    fn instance(&self) -> &ProviderInstanceId {
        &self.instance
    }

    async fn send(
        &self,
        conversation: &ConversationId,
        content: &Markdown,
    ) -> Result<Delivered, DeliveryError> {
        if conversation != &self.conversation {
            return Err(DeliveryError::Rejected {
                reason: "the conversation is not the verified private chat".to_owned(),
            });
        }
        if content.as_str().len() > PLAIN_TEXT_LIMIT {
            return Err(DeliveryError::Rejected {
                reason: format!(
                    "the message is longer than {PLAIN_TEXT_LIMIT} bytes and splitting is not available yet"
                ),
            });
        }
        // Plain text for now: the Markdown is sent as written, not rendered.
        let sent = self
            .api
            .send_text(self.chat.get(), content.as_str())
            .await?;
        let message_id =
            MessageId::new(sent.message_id.to_string()).map_err(|_| DeliveryError::Ambiguous {
                reason: "the reply had no usable message id".to_owned(),
            })?;
        Ok(Delivered { message_id })
    }
}
