//! Turns the raw elements of a `getUpdates` reply into provider-neutral updates.
//!
//! This is where the owner is authenticated. A message counts only when it comes
//! from the configured owner's account, in the configured private chat, and not
//! from a bot. Anything else is `Unauthorized`, and its content is dropped here.
//! Routing never sees an update that has not passed this check.

use serde::Deserialize;
use serde_json::Value;

use super::settings::ChatId;
use crate::{
    domain::{ConversationId, MessageId},
    messaging::{Content, Inbound, Received, Update},
};

/// Most updates asked for in one call. Telegram accepts up to 100.
pub(super) const MAX_BATCH: u8 = 100;

/// The fields of an update that matter. Other fields are ignored, so Telegram
/// adding fields does not break parsing.
#[derive(Deserialize)]
struct WireUpdate {
    message: Option<WireMessage>,
}

#[derive(Deserialize)]
struct WireMessage {
    message_id: i64,
    from: Option<WireUser>,
    chat: WireChat,
    text: Option<String>,
    reply_to_message: Option<WireReference>,
}

#[derive(Deserialize)]
struct WireUser {
    id: i64,
    is_bot: bool,
}

#[derive(Deserialize)]
struct WireChat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct WireReference {
    message_id: i64,
}

/// Converts the elements of one reply. An element with no usable `update_id` is
/// dropped: it cannot be confirmed, and it must not hold back the others. An
/// element that cannot be read but has an id is kept as `Ignored`, so it is
/// confirmed and does not come back forever.
pub(super) fn parse_updates(
    elements: &[Value],
    owner: ChatId,
    conversation: &ConversationId,
) -> Vec<Update> {
    elements
        .iter()
        .filter_map(|element| {
            let id = element.get("update_id")?.as_i64().filter(|id| *id >= 0)?;
            let received = match WireUpdate::deserialize(element) {
                Ok(update) => classify(update, owner, conversation),
                Err(_) => Received::Ignored("malformed update"),
            };
            Some(Update { id, received })
        })
        .collect()
}

fn classify(update: WireUpdate, owner: ChatId, conversation: &ConversationId) -> Received {
    let Some(message) = update.message else {
        return Received::Ignored("not a new message");
    };
    let owner = owner.get();
    let from_owner = message
        .from
        .as_ref()
        .is_some_and(|user| !user.is_bot && user.id == owner);
    // A private chat's id is its owner's account id, so both must match.
    let in_owner_chat = message.chat.kind == "private" && message.chat.id == owner;
    if !(from_owner && in_owner_chat) {
        return Received::Unauthorized;
    }

    let Ok(id) = MessageId::new(message.message_id.to_string()) else {
        return Received::Ignored("malformed update");
    };
    let reply_to = match message.reply_to_message {
        Some(reference) => match MessageId::new(reference.message_id.to_string()) {
            Ok(id) => Some(id),
            Err(_) => return Received::Ignored("malformed update"),
        },
        None => None,
    };
    let content = match message.text {
        Some(text) if !text.trim().is_empty() => Content::Text(text),
        _ => Content::Other,
    };
    Received::Message(Inbound {
        conversation: conversation.clone(),
        message: id,
        reply_to,
        content,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const OWNER: i64 = 42;

    fn owner() -> ChatId {
        ChatId::try_from(OWNER).unwrap()
    }

    fn conversation() -> ConversationId {
        ConversationId::new(OWNER.to_string()).unwrap()
    }

    fn parse(elements: Vec<Value>) -> Vec<Update> {
        parse_updates(&elements, owner(), &conversation())
    }

    fn text_update(id: i64, message: i64, text: &str) -> Value {
        json!({
            "update_id": id,
            "message": {
                "message_id": message,
                "from": { "id": OWNER, "is_bot": false },
                "chat": { "id": OWNER, "type": "private" },
                "text": text,
            }
        })
    }

    #[test]
    fn an_owner_text_message_in_the_private_chat_is_received() {
        let updates = parse(vec![text_update(10, 7, "hello")]);

        assert_eq!(
            updates,
            vec![Update {
                id: 10,
                received: Received::Message(Inbound {
                    conversation: conversation(),
                    message: MessageId::new("7").unwrap(),
                    reply_to: None,
                    content: Content::Text("hello".to_owned()),
                }),
            }]
        );
    }

    #[test]
    fn a_reply_keeps_only_the_id_of_the_message_it_replies_to() {
        let mut element = text_update(11, 8, "continue");
        element["message"]["reply_to_message"] = json!({ "message_id": 5, "text": "secret" });

        let updates = parse(vec![element]);

        let Received::Message(inbound) = &updates[0].received else {
            panic!("expected a message");
        };
        assert_eq!(inbound.reply_to, Some(MessageId::new("5").unwrap()));
    }

    #[test]
    fn another_account_is_unauthorized_even_in_the_owner_chat() {
        let mut element = text_update(12, 9, "hi");
        element["message"]["from"]["id"] = json!(OWNER + 1);

        assert_eq!(parse(vec![element])[0].received, Received::Unauthorized);
    }

    #[test]
    fn a_group_is_unauthorized_even_when_the_owner_wrote_in_it() {
        let mut element = text_update(13, 9, "hi");
        element["message"]["chat"] = json!({ "id": -100, "type": "group" });

        assert_eq!(parse(vec![element])[0].received, Received::Unauthorized);
    }

    #[test]
    fn a_bot_is_unauthorized() {
        let mut element = text_update(14, 9, "hi");
        element["message"]["from"]["is_bot"] = json!(true);

        assert_eq!(parse(vec![element])[0].received, Received::Unauthorized);
    }

    #[test]
    fn a_message_without_a_sender_is_unauthorized() {
        let mut element = text_update(15, 9, "hi");
        element["message"].as_object_mut().unwrap().remove("from");

        assert_eq!(parse(vec![element])[0].received, Received::Unauthorized);
    }

    #[test]
    fn an_edit_is_ignored_and_not_taken_as_a_new_prompt() {
        let edit = json!({
            "update_id": 16,
            "edited_message": { "message_id": 9, "text": "changed" }
        });

        assert_eq!(
            parse(vec![edit])[0].received,
            Received::Ignored("not a new message")
        );
    }

    #[test]
    fn a_non_text_message_from_the_owner_is_received_without_content() {
        let mut element = text_update(17, 9, "");
        element["message"].as_object_mut().unwrap().remove("text");

        let updates = parse(vec![element]);

        let Received::Message(inbound) = &updates[0].received else {
            panic!("expected a message");
        };
        assert_eq!(inbound.content, Content::Other);
    }

    #[test]
    fn a_malformed_element_with_an_id_is_kept_as_ignored_so_it_can_be_confirmed() {
        let broken = json!({ "update_id": 18, "message": { "message_id": "nine" } });

        assert_eq!(
            parse(vec![broken])[0],
            Update {
                id: 18,
                received: Received::Ignored("malformed update"),
            }
        );
    }

    #[test]
    fn an_element_without_a_usable_id_is_dropped_and_the_rest_are_kept() {
        let no_id = json!({ "message": { "message_id": 1 } });
        let negative = json!({ "update_id": -1 });
        let valid = text_update(19, 3, "ok");

        let updates = parse(vec![no_id, negative, valid]);

        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].id, 19);
    }

    #[test]
    fn a_blank_text_is_not_a_prompt() {
        let blank = text_update(20, 4, "   ");

        let updates = parse(vec![blank]);

        let Received::Message(inbound) = &updates[0].received else {
            panic!("expected a message");
        };
        assert_eq!(inbound.content, Content::Other);
    }
}
