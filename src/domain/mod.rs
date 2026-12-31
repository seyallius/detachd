//! Pure domain model: identities, invariants and state machines. No I/O.
//!
//! Values are validated at construction ("parse, don't validate"), so the rest
//! of the program can rely on them. Only entities needed by Milestone 1's
//! persistence schema are modelled here; notifications and agent events arrive
//! with the milestones that use them.

mod execution;
mod id;
mod inbound;
mod message;
mod path;
mod project;
mod session;

pub use execution::{Execution, ExecutionState};
pub use id::{
    ConversationId, ExecutionId, MessageId, NativeSessionId, NotificationId, ProjectId,
    ProviderInstanceId, SessionId,
};
pub use inbound::{Command, MAX_LISTED_PROJECTS, MAX_PROMPT_BYTES, Reply, parse_command};
pub use message::{MessageKey, MessageMapping};
pub use path::AbsolutePath;
pub use project::{Access, Project, ProjectName, access};
pub use session::{AgentKind, NativeSession, Session};

/// A value that violates a domain invariant.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    #[error("{what} must not be empty")]
    Empty { what: &'static str },
    #[error("{what} must be at most {max} bytes")]
    TooLong { what: &'static str, max: usize },
    #[error("{what} contains the invalid character {found:?}")]
    InvalidCharacter { what: &'static str, found: char },
    #[error("{what} is not a valid UUID")]
    InvalidUuid { what: &'static str },
    #[error("path must be absolute and canonical (no `.`, `..` or redundant separators)")]
    NotCanonicalPath,
    #[error("unknown {what} `{value}`")]
    UnknownValue { what: &'static str, value: String },
    #[error("an execution cannot move from {from} to {to}")]
    InvalidTransition {
        from: ExecutionState,
        to: ExecutionState,
    },
}
