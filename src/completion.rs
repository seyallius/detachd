//! The notification for a completed agent turn: its canonical Markdown, and the
//! notice that stands in for reply text which cannot be sent in full.
//!
//! The daemon composes it inside the transaction that authorized the session, so
//! the project in the header is the one that authorized the notification. The
//! reply text is copied unchanged, and the header comes first, so a reply that
//! leaves a code fence open cannot swallow the header.

#![allow(
    dead_code,
    reason = "the completion handler calls this; wired by the completion commit"
)]

use crate::{
    domain::{AgentKind, DomainError, ProjectName, SessionId},
    messaging::Markdown,
};

/// Shown in place of reply text that is absent or blank.
const NO_TEXT: &str = "No reply text was provided.";

/// How many characters of the session id the header shows. Display only; the
/// session itself is identified by its full id.
const SHOWN_ID_LEN: usize = 8;

/// Why reply text is not in the notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Omission {
    /// Too large to send to the daemon, even after JSON escaping.
    TooLargeToSend,
    /// Too large for one notification. The limit is queue policy.
    TooLargeToQueue,
}

/// The reply text of a completed turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Body<'a> {
    Text(&'a str),
    /// Left out. `bytes` is the length of the reply as the agent produced it.
    Omitted { bytes: u64, reason: Omission },
}

/// Reply text the daemon owns, so that it can be moved to the database thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedBody {
    /// Empty or blank text is stated as absent in the notification.
    Text(String),
    Omitted {
        bytes: u64,
        reason: Omission,
    },
}

impl OwnedBody {
    /// The length of the reply as the agent produced it.
    pub(crate) fn bytes(&self) -> u64 {
        match self {
            Self::Text(text) => text.len() as u64,
            Self::Omitted { bytes, .. } => *bytes,
        }
    }

    pub(crate) fn as_body(&self) -> Body<'_> {
        match self {
            Self::Text(text) => Body::Text(text.as_str()),
            Self::Omitted { bytes, reason } => Body::Omitted {
                bytes: *bytes,
                reason: *reason,
            },
        }
    }
}

/// Composes the notification for one turn: a header naming the agent, the project
/// and the session, the background tasks still in flight, then the reply text.
///
/// # Errors
///
/// Fails only if the composed text is empty, which the header rules out.
pub(crate) fn compose(
    agent: AgentKind,
    project: &ProjectName,
    session: &SessionId,
    background_tasks: u32,
    body: Body<'_>,
) -> Result<Markdown, DomainError> {
    let mut text = format!(
        "**{}** · project `{project}` · session `{}`",
        agent_name(agent),
        short(session)
    );
    if background_tasks > 0 {
        let noun = if background_tasks == 1 { "task" } else { "tasks" };
        text.push_str(&format!(
            "\n{background_tasks} background {noun} reported in flight."
        ));
    }
    text.push_str("\n\n");
    match body {
        Body::Text(reply) if reply.trim().is_empty() => text.push_str(NO_TEXT),
        Body::Text(reply) => text.push_str(reply),
        Body::Omitted { bytes, reason } => text.push_str(&format!(
            "Reply text omitted: {bytes} bytes, {}. Read the reply in the session.",
            omission_reason(reason)
        )),
    }
    Markdown::new(text)
}

fn agent_name(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "Claude Code",
    }
}

fn short(session: &SessionId) -> String {
    session.to_string().chars().take(SHOWN_ID_LEN).collect()
}

fn omission_reason(reason: Omission) -> &'static str {
    match reason {
        Omission::TooLargeToSend => "too large to send with the completion",
        Omission::TooLargeToQueue => "larger than one notification can hold",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> SessionId {
        "0f8fad5b-d9cb-469f-a165-8cd0ce6a9a3e".parse().unwrap()
    }

    fn project() -> ProjectName {
        ProjectName::new("app").unwrap()
    }

    fn compose_text(background: u32, body: Body<'_>) -> String {
        compose(AgentKind::Claude, &project(), &session(), background, body)
            .unwrap()
            .as_str()
            .to_owned()
    }

    #[test]
    fn the_header_names_the_agent_project_and_session_before_the_reply() {
        let text = compose_text(0, Body::Text("Done."));

        assert_eq!(
            text,
            "**Claude Code** · project `app` · session `0f8fad5b`\n\nDone."
        );
    }

    #[test]
    fn the_reply_is_copied_unchanged_even_with_an_open_fence() {
        let reply = "```rust\nfn main() {\n";

        let text = compose_text(0, Body::Text(reply));

        assert!(text.ends_with(&format!("\n\n{reply}")), "{text:?}");
    }

    #[test]
    fn background_tasks_are_counted_in_the_header_not_described() {
        assert!(compose_text(1, Body::Text("x")).contains("\n1 background task reported"));
        assert!(compose_text(3, Body::Text("x")).contains("\n3 background tasks reported"));
        assert!(!compose_text(0, Body::Text("x")).contains("background"));
    }

    #[test]
    fn an_absent_or_blank_reply_says_so() {
        for reply in ["", "  \n\t"] {
            let text = compose_text(0, Body::Text(reply));
            assert!(text.ends_with(NO_TEXT), "{reply:?}: {text:?}");
        }
    }

    #[test]
    fn an_omitted_reply_is_stated_with_its_size_and_reason() {
        let text = compose_text(
            0,
            Body::Omitted {
                bytes: 3_000_000,
                reason: Omission::TooLargeToQueue,
            },
        );

        assert!(text.contains("omitted: 3000000 bytes"), "{text}");
        assert!(text.contains("larger than one notification"), "{text}");
    }
}
