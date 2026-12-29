//! The Telegram Bot API adapter. Telegram-compatible services that speak the same
//! API, such as Rasagram, use it with a different endpoint.

mod client;
pub mod credentials;
mod delivery;
#[cfg(test)]
pub(crate) mod mock;
mod render;
pub mod settings;
#[cfg(test)]
mod tests;

use std::time::Duration;

use client::Api;
use credentials::BotToken;
use render::Plan;
use settings::{ApiEndpoint, ChatId, Format, TelegramSettings};

use crate::{
    domain::{ConversationId, DomainError, ProviderInstanceId},
    messaging::{Cursor, DeliveryError, Markdown, MessagingProvider, Step},
};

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
    format: Format,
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
            format: settings.format,
        })
    }

    /// The one conversation this provider sends to: the verified private chat.
    pub fn conversation(&self) -> &ConversationId {
        &self.conversation
    }
}

/// A notification as its canonical units. Built from the content alone, so the
/// same content always has the same units, whatever format it is sent in.
pub struct TelegramPlan(Plan);

impl MessagingProvider for TelegramProvider {
    type Plan = TelegramPlan;

    fn instance(&self) -> &ProviderInstanceId {
        &self.instance
    }

    fn plan(&self, content: &Markdown) -> Result<TelegramPlan, DeliveryError> {
        Ok(TelegramPlan(render::plan(content)))
    }

    fn start(&self, plan: &TelegramPlan) -> Cursor {
        delivery::start(self.format, &plan.0)
    }

    fn is_complete(&self, plan: &TelegramPlan, cursor: &Cursor) -> bool {
        delivery::is_complete(self.format, &plan.0, cursor)
    }

    async fn send_next(
        &self,
        conversation: &ConversationId,
        plan: &TelegramPlan,
        cursor: &Cursor,
    ) -> Step {
        self.send_part(conversation, &plan.0, cursor).await
    }
}
