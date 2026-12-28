//! Identifier types. Distinct types prevent mixing up ids that are all strings
//! or UUIDs underneath.

use std::{fmt, str::FromStr};

use uuid::Uuid;

use super::DomainError;

/// Upper bound for externally supplied opaque identifiers.
const MAX_OPAQUE_LEN: usize = 256;

/// Internal identifier: a random UUID that is stable for the entity's lifetime.
macro_rules! uuid_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
            /// Generates a new random identifier.
            pub fn random() -> Self {
                Self(Uuid::new_v4())
            }

            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl From<Uuid> for $name {
            fn from(uuid: Uuid) -> Self {
                Self(uuid)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = DomainError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s)
                    .map(Self)
                    .map_err(|_| DomainError::InvalidUuid { what: stringify!($name) })
            }
        }
    };
}

/// External identifier: an opaque, non-empty, bounded string without control
/// characters, compared exactly as given.
macro_rules! opaque_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
                let value = value.into();
                validate_opaque(stringify!($name), &value)?;
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = DomainError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::new(s)
            }
        }
    };
}

fn validate_opaque(what: &'static str, value: &str) -> Result<(), DomainError> {
    if value.is_empty() {
        return Err(DomainError::Empty { what });
    }
    if value.len() > MAX_OPAQUE_LEN {
        return Err(DomainError::TooLong {
            what,
            max: MAX_OPAQUE_LEN,
        });
    }
    match value.chars().find(|c| c.is_control()) {
        Some(found) => Err(DomainError::InvalidCharacter { what, found }),
        None => Ok(()),
    }
}

uuid_id!(
    /// Stable internal identity of a registered project.
    ProjectId
);
uuid_id!(
    /// Stable internal identity of a session, independent of any agent's own id.
    SessionId
);
uuid_id!(
    /// Stable internal identity of one prompt execution.
    ExecutionId
);
uuid_id!(
    /// Stable internal identity of one outbound notification.
    NotificationId
);

opaque_id!(
    /// A native agent session id. Only meaningful together with its agent; see
    /// [`NativeSession`](super::NativeSession).
    NativeSessionId
);
opaque_id!(
    /// A configured messaging provider instance (not the provider kind).
    ProviderInstanceId
);
opaque_id!(
    /// A conversation (chat) within a provider instance.
    ConversationId
);
opaque_id!(
    /// A message within a conversation. Unique only together with its
    /// conversation and provider instance; see [`MessageKey`](super::MessageKey).
    MessageId
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_ids_are_unique() {
        assert_ne!(SessionId::random(), SessionId::random());
    }

    #[test]
    fn uuid_ids_round_trip_through_text() {
        let id = ProjectId::random();
        assert_eq!(id.to_string().parse::<ProjectId>().unwrap(), id);
        assert_eq!(ProjectId::from(id.as_uuid()), id);
    }

    #[test]
    fn uuid_ids_reject_garbage() {
        let expected = DomainError::InvalidUuid { what: "SessionId" };
        assert_eq!("nope".parse::<SessionId>(), Err(expected));
    }

    #[test]
    fn opaque_ids_accept_ordinary_values() {
        assert_eq!(MessageId::new("42").unwrap().as_str(), "42");
        let conversation = ConversationId::new("-1001234").unwrap();
        assert_eq!(conversation.to_string(), "-1001234");
        assert!(MessageId::new("x".repeat(MAX_OPAQUE_LEN)).is_ok());
    }

    #[test]
    fn opaque_ids_reject_empty_oversized_and_control_characters() {
        let empty = DomainError::Empty { what: "MessageId" };
        assert_eq!(MessageId::new(""), Err(empty));

        let too_long = DomainError::TooLong {
            what: "MessageId",
            max: MAX_OPAQUE_LEN,
        };
        let oversized = "x".repeat(MAX_OPAQUE_LEN + 1);
        assert_eq!(MessageId::new(oversized), Err(too_long));

        let control = DomainError::InvalidCharacter {
            what: "NativeSessionId",
            found: '\n',
        };
        assert_eq!(NativeSessionId::new("a\nb"), Err(control));
    }
}
