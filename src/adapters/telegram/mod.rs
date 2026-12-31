//! The Telegram Bot API adapter. Telegram-compatible services that speak the same
//! API, such as Rasagram, use it with a different endpoint.

mod client;
pub mod credentials;
mod delivery;
mod inbound;
#[cfg(test)]
pub(crate) mod mock;
mod render;
pub mod settings;
#[cfg(test)]
mod tests;

use std::{path::Path, time::Duration};

use client::Api;
use credentials::{BotToken, load_bot_token};
use render::Plan;
use settings::{ApiEndpoint, ChatId, Format, TelegramSettings};

use crate::{
    domain::{ConversationId, DomainError, ProviderInstanceId},
    messaging::{
        Cursor, DeliveryError, Destination, MAX_UPDATE_BATCH, Markdown, MessagingProvider, Step,
        Update, Updates,
    },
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

/// The destination that `settings` and `token` name, without contacting the API.
/// The bot's id comes from the token, which the API must confirm when the
/// provider connects, so a token for another bot is refused there. Both paths
/// use this function, so what is bound at enqueue is what the sender sends to.
pub fn destination(
    settings: &TelegramSettings,
    token: &BotToken,
) -> Result<Destination, DomainError> {
    Ok(Destination {
        instance: instance_id(&settings.api_url, token.bot_id())?,
        conversation: ConversationId::new(settings.chat_id.get().to_string())?,
    })
}

/// Why a destination could not be bound. The token itself is never included.
#[derive(Debug, thiserror::Error)]
pub enum BindError {
    #[error("the bot token is missing or invalid")]
    Credentials,
    #[error(transparent)]
    Domain(#[from] DomainError),
}

/// Binds the destination of `settings`, reading the token file on the blocking
/// pool. Reads the file again on every call, so a rotated token takes effect.
pub async fn bind(
    settings: &TelegramSettings,
    token_file: &Path,
) -> Result<Destination, BindError> {
    let path = token_file.to_owned();
    let token = tokio::task::spawn_blocking(move || load_bot_token(&path))
        .await
        .map_err(|_| BindError::Credentials)?
        .map_err(|_| BindError::Credentials)?;
    Ok(destination(settings, &token)?)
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

impl ConnectError {
    /// What status shows for this failure, as one fixed text. Provider reasons are
    /// fixed texts too. Never the token, a URL, a bot id or a chat id: those belong
    /// in the daemon log only.
    pub fn status_reason(&self) -> String {
        match self {
            Self::Identity(error) => format!("cannot reach the bot: {error}"),
            Self::NotABot => "the account at api_url is not a bot".to_owned(),
            Self::BotMismatch { .. } => {
                "the token is for a different bot than api_url reports; check the token file \
                 and api_url"
                    .to_owned()
            }
            Self::Destination(error) => format!("cannot verify the chat: {error}"),
            Self::NotPrivate { .. } => "chat_id is not your private chat with this bot".to_owned(),
            Self::ChatMismatch { .. } => {
                "the API reported a different chat than chat_id".to_owned()
            }
            Self::Domain(_) => "the configuration is not valid".to_owned(),
        }
    }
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
        let bound = destination(settings, &token)?;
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
            instance: bound.instance,
            chat: settings.chat_id,
            conversation: bound.conversation,
            format: settings.format,
        })
    }

    /// The one conversation this provider sends to: the verified private chat.
    pub fn conversation(&self) -> &ConversationId {
        &self.conversation
    }
}

impl Updates for TelegramProvider {
    async fn fetch(
        &self,
        offset: i64,
        wait: Duration,
        limit: u8,
    ) -> Result<Vec<Update>, DeliveryError> {
        let elements = self
            .api
            .get_updates(offset, wait, limit.min(MAX_UPDATE_BATCH))
            .await?;
        Ok(inbound::parse_updates(
            &elements,
            self.chat,
            &self.conversation,
        ))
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

#[cfg(test)]
mod binding_tests {
    use std::{fs, future::Future, os::unix::fs::PermissionsExt};

    use super::*;

    fn settings() -> TelegramSettings {
        TelegramSettings {
            api_url: ApiEndpoint::try_from("https://api.telegram.org".to_owned()).unwrap(),
            chat_id: ChatId::try_from(42).unwrap(),
            format: Format::Plain,
        }
    }

    /// Writes a token file readable only by its owner, with `text` as the token.
    fn token_file(dir: &Path, text: &str) -> std::path::PathBuf {
        let path = dir.join("telegram.token");
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    #[test]
    fn a_valid_token_binds_the_bot_and_chat_without_contacting_the_api() {
        let dir = tempfile::tempdir().unwrap();
        let path = token_file(dir.path(), "123:SECRET-test-token\n");

        let bound = block_on(bind(&settings(), &path)).unwrap();

        assert_eq!(
            bound.instance,
            instance_id(&settings().api_url, 123).unwrap()
        );
        assert_eq!(bound.conversation.as_str(), "42");
    }

    #[test]
    fn a_missing_or_malformed_token_cannot_bind_a_destination() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.token");
        let malformed = token_file(dir.path(), "not-a-token");

        for path in [missing, malformed] {
            let result = block_on(bind(&settings(), &path));
            assert!(matches!(result, Err(BindError::Credentials)), "{path:?}");
        }
    }

    /// Runs `future` to completion on a small runtime, for tests of async helpers.
    fn block_on<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }
}
