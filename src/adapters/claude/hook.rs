//! The hook payload Detachd reads, reduced to the agent-neutral event.

use std::{
    ffi::OsString,
    io::{self, Read},
};

use serde::Deserialize;
use serde_json::Value;

use crate::{
    domain::AgentKind,
    ipc::{CompletedTurn, Completion, ReplyText},
};

/// Largest payload read. A `Stop` payload carries the whole final reply.
const MAX_PAYLOAD: u64 = 8 * 1024 * 1024;

/// The environment variable that carries an execution's marker into the agent and
/// its hooks. Set only on the process Detachd starts for a managed execution.
pub const EXECUTION_NONCE_ENV: &str = "DETACHD_EXECUTION_NONCE";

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

/// The fields of a `Stop` payload. The newer fields are read as raw values, so
/// that an unexpected type cannot stop the session from being recorded.
#[derive(Deserialize)]
struct Stop {
    session_id: String,
    cwd: String,
    #[serde(default)]
    last_assistant_message: Value,
    #[serde(default)]
    background_tasks: Value,
}

/// Reads one payload. `None` for events Detachd has no use for.
///
/// `project_dir` is the hook's `CLAUDE_PROJECT_DIR`: where the session was
/// started. The payload's `cwd` is only where it is now, and follows `cd`.
pub fn completed_turn(
    input: impl Read,
    project_dir: Option<OsString>,
) -> Result<Option<CompletedTurn>, PayloadError> {
    Ok(stop_report(input, project_dir, None)?.map(|completion| completion.turn))
}

/// Reads a `Stop` payload as the completion it reports, with the reply text as
/// the agent gave it. The reply is never read from the transcript.
pub fn stop_report(
    input: impl Read,
    project_dir: Option<OsString>,
    execution_nonce: Option<String>,
) -> Result<Option<Completion>, PayloadError> {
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
    Ok(Some(Completion {
        turn: CompletedTurn {
            agent: AgentKind::Claude.as_str().to_owned(),
            session_id: stop.session_id,
            start_dir,
            current_dir: stop.cwd.into(),
        },
        background_tasks: background_count(&stop.background_tasks),
        reply: reply_text(stop.last_assistant_message),
        execution_nonce,
    }))
}

/// Only a string is reply text. Absent, null or any other type means no text.
fn reply_text(message: Value) -> ReplyText {
    match message {
        Value::String(text) => ReplyText::Text { text },
        _ => ReplyText::Absent,
    }
}

/// The number of background tasks the agent reports. Their descriptions are
/// never read.
fn background_count(tasks: &Value) -> u32 {
    tasks
        .as_array()
        .map_or(0, |tasks| u32::try_from(tasks.len()).unwrap_or(u32::MAX))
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
    fn the_reply_text_and_background_tasks_are_read_when_present() {
        let payload = r#"{"hook_event_name":"Stop","session_id":"s","cwd":"/w",
            "last_assistant_message":"Done.","background_tasks":[{"id":"a"},{"id":"b"}]}"#;

        let report = stop_report(payload.as_bytes(), Some("/w".into()), None)
            .unwrap()
            .unwrap();

        assert_eq!(
            report.reply,
            ReplyText::Text {
                text: "Done.".to_owned()
            }
        );
        assert_eq!(report.background_tasks, 2);
    }

    #[test]
    fn a_missing_or_odd_reply_is_absent_and_never_breaks_the_session() {
        for message in ["null", "42", r#"["x"]"#, "{}"] {
            let payload = format!(
                r#"{{"hook_event_name":"Stop","session_id":"s","cwd":"/w",
                    "last_assistant_message":{message},"background_tasks":"many"}}"#
            );

            let report = stop_report(payload.as_bytes(), Some("/w".into()), None)
                .unwrap()
                .unwrap();

            assert_eq!(report.reply, ReplyText::Absent, "{message}");
            assert_eq!(report.background_tasks, 0, "{message}");
            assert_eq!(report.turn.session_id, "s");
        }
        let missing = r#"{"hook_event_name":"Stop","session_id":"s","cwd":"/w"}"#;
        let report = stop_report(missing.as_bytes(), Some("/w".into()), None)
            .unwrap()
            .unwrap();
        assert_eq!(report.reply, ReplyText::Absent);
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

    #[test]
    fn the_execution_marker_travels_with_the_completion_it_belongs_to() {
        let payload = r#"{"hook_event_name":"Stop","session_id":"s","cwd":"/w"}"#;

        let marked = stop_report(payload.as_bytes(), Some("/w".into()), Some("n0nce".into()))
            .unwrap()
            .unwrap();
        assert_eq!(marked.execution_nonce.as_deref(), Some("n0nce"));

        let plain = stop_report(payload.as_bytes(), Some("/w".into()), None)
            .unwrap()
            .unwrap();
        assert_eq!(plain.execution_nonce, None);
    }
}

