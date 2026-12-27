//! The hook payload Detachd reads, reduced to the agent-neutral event.

use std::ffi::OsString;
use std::io::{self, Read};

use serde::Deserialize;

use crate::domain::AgentKind;
use crate::ipc::CompletedTurn;

/// Largest payload read. A `Stop` payload carries the whole final reply.
const MAX_PAYLOAD: u64 = 8 * 1024 * 1024;

/// A payload that cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum PayloadError {
    #[error("cannot read the hook payload")]
    Read(#[from] io::Error),
    #[error("the hook payload exceeds {} bytes", MAX_PAYLOAD)]
    TooLarge,
    #[error("the hook payload is not what Claude Code sends")]
    Malformed(#[from] serde_json::Error),
    #[error("CLAUDE_PROJECT_DIR is not set; is this running as a Claude Code hook?")]
    NoProjectDir,
}

#[derive(Deserialize)]
struct Event {
    hook_event_name: String,
}

#[derive(Deserialize)]
struct Stop {
    session_id: String,
    cwd: String,
}

/// Reads one payload. `None` for events Detachd has no use for.
///
/// `project_dir` is the hook's `CLAUDE_PROJECT_DIR`: where the session was
/// started. The payload's `cwd` is only where it is now, and follows `cd`.
pub fn completed_turn(
    input: impl Read,
    project_dir: Option<OsString>,
) -> Result<Option<CompletedTurn>, PayloadError> {
    let mut payload = Vec::new();
    input.take(MAX_PAYLOAD + 1).read_to_end(&mut payload)?;
    if payload.len() as u64 > MAX_PAYLOAD {
        return Err(PayloadError::TooLarge);
    }
    let event: Event = serde_json::from_slice(&payload)?;
    if event.hook_event_name != "Stop" {
        return Ok(None);
    }
    let stop: Stop = serde_json::from_slice(&payload)?;
    let start_dir = project_dir
        .filter(|dir| !dir.is_empty())
        .ok_or(PayloadError::NoProjectDir)?;
    Ok(Some(CompletedTurn {
        agent: AgentKind::Claude.as_str().to_owned(),
        session_id: stop.session_id,
        start_dir,
        current_dir: stop.cwd.into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STOP: &str = include_str!("../../../tests/fixtures/claude/stop.json");
    const STOP_AFTER_CD: &str = include_str!("../../../tests/fixtures/claude/stop-after-cd.json");
    const SESSION_START: &str = include_str!("../../../tests/fixtures/claude/session-start.json");
    const SESSION_END: &str = include_str!("../../../tests/fixtures/claude/session-end.json");

    fn read(payload: &str) -> Result<Option<CompletedTurn>, PayloadError> {
        completed_turn(payload.as_bytes(), Some("/home/owner/project".into()))
    }

    #[test]
    fn a_captured_stop_payload_becomes_a_completed_turn() {
        let turn = read(STOP).unwrap().unwrap();

        let expected = CompletedTurn {
            agent: "claude".to_owned(),
            session_id: "dfb32d70-8f4b-4c6d-85e6-48a9253a16c6".to_owned(),
            start_dir: "/home/owner/project".into(),
            current_dir: "/home/owner/project".into(),
        };
        assert_eq!(turn, expected);
    }

    #[test]
    fn the_starting_directory_does_not_follow_cd() {
        let turn = read(STOP_AFTER_CD).unwrap().unwrap();

        assert_eq!(turn.start_dir, "/home/owner/project");
        assert_eq!(turn.current_dir, "/home/owner/project/sub");
    }

    #[test]
    fn other_events_are_ignored() {
        for payload in [SESSION_START, SESSION_END, r#"{"hook_event_name":"Later"}"#] {
            assert_eq!(read(payload).unwrap(), None, "{payload}");
        }
    }

    #[test]
    fn unusable_payloads_are_rejected() {
        for payload in ["", "not json", "[]", "{}", r#"{"hook_event_name":"Stop"}"#] {
            let result = read(payload);
            assert!(
                matches!(result, Err(PayloadError::Malformed(_))),
                "{payload}"
            );
        }
    }

    #[test]
    fn an_oversized_payload_is_rejected() {
        let input = io::repeat(b' ').take(MAX_PAYLOAD + 1);

        let result = completed_turn(input, Some("/w".into()));

        assert!(matches!(result, Err(PayloadError::TooLarge)), "{result:?}");
    }

    #[test]
    fn a_stop_without_the_project_directory_is_rejected() {
        for project_dir in [None, Some(OsString::new())] {
            let result = completed_turn(STOP.as_bytes(), project_dir);
            assert!(
                matches!(result, Err(PayloadError::NoProjectDir)),
                "{result:?}"
            );
        }
    }
}
