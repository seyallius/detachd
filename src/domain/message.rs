use super::{ConversationId, MessageId, ProviderInstanceId, SessionId};

/// Globally unique identity of an external message: the same message id may
/// legitimately recur in another conversation or provider instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MessageKey {
    pub provider: ProviderInstanceId,
    pub conversation: ConversationId,
    pub message: MessageId,
}

/// Routes an external message to exactly one internal session. Unknown keys
/// have no mapping and must be rejected, never guessed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageMapping {
    pub key: MessageKey,
    pub session_id: SessionId,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn key(provider: &str, conversation: &str, message: &str) -> MessageKey {
        MessageKey {
            provider: ProviderInstanceId::new(provider).unwrap(),
            conversation: ConversationId::new(conversation).unwrap(),
            message: MessageId::new(message).unwrap(),
        }
    }

    #[test]
    fn same_message_id_in_another_scope_is_a_different_key() {
        let first = SessionId::random();
        let second = SessionId::random();
        let third = SessionId::random();
        let mut routes = HashMap::new();
        routes.insert(key("tg-main", "100", "7"), first);
        routes.insert(key("tg-main", "200", "7"), second);
        routes.insert(key("tg-alt", "100", "7"), third);

        assert_eq!(routes.len(), 3);
        assert_eq!(routes[&key("tg-main", "100", "7")], first);
        assert_eq!(routes[&key("tg-main", "200", "7")], second);
        assert_eq!(routes[&key("tg-alt", "100", "7")], third);
        assert!(!routes.contains_key(&key("tg-main", "100", "8")));
    }
}
