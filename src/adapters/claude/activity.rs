//! Native activity: whether a Claude Code instance is using a session right now.
//!
//! A remote run must not start while a native instance owns the same session,
//! because two processes resuming one session can lose messages. `claude agents
//! --json` lists live sessions with their `sessionId`. This check fails closed:
//! if the listing cannot be run, read or parsed, the session is held. The race
//! between this check and a native start is residual and documented.

use std::{path::Path, process::Stdio, time::Duration};

use serde_json::Value;
use tokio::io::AsyncReadExt;

use super::run::scrubbed;
use crate::domain::NativeSessionId;

/// Largest listing read. Live sessions are few, so this is generous.
const MAX_LISTING: u64 = 256 * 1024;

/// How long the listing may take before the session is held.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What the listing says about a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// No live instance lists this session, so a remote run may start.
    Free,
    /// A live instance lists it, idle or busy.
    Busy,
    /// The listing could not be obtained or understood. Treated as busy.
    Unknown,
}

/// Asks Claude Code which sessions are live, from `dir` and with the owner's
/// configuration.
pub async fn check(binary: &Path, native: &NativeSessionId, dir: &Path) -> Activity {
    let mut command = scrubbed(binary, dir);
    command.args(["agents", "--json"]);
    let spawned = tokio::process::Command::from(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let Ok(mut child) = spawned else {
        return Activity::Unknown;
    };
    let Some(stdout) = child.stdout.take() else {
        return Activity::Unknown;
    };
    let read = async {
        let mut listing = Vec::new();
        let mut limited = stdout.take(MAX_LISTING + 1);
        let read = limited.read_to_end(&mut listing).await;
        let status = child.wait().await;
        (read, status, listing)
    };
    match tokio::time::timeout(TIMEOUT, read).await {
        Ok((Ok(_), Ok(status), listing)) if status.success() => busy_for(&listing, native),
        _ => Activity::Unknown,
    }
}

/// Reads a listing. A session is busy when any entry names it, whatever its status.
pub fn busy_for(listing: &[u8], native: &NativeSessionId) -> Activity {
    if listing.len() as u64 > MAX_LISTING {
        return Activity::Unknown;
    }
    let Ok(Value::Array(entries)) = serde_json::from_slice::<Value>(listing) else {
        return Activity::Unknown;
    };
    // An entry we cannot identify could be the session, so it holds the session.
    let mut listed = false;
    for entry in &entries {
        match entry.get("sessionId").and_then(Value::as_str) {
            Some(id) => listed |= id == native.as_str(),
            None => return Activity::Unknown,
        }
    }
    if listed {
        Activity::Busy
    } else {
        Activity::Free
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "3f1c5a2e-8d4b-4c6a-9e7f-0a1b2c3d4e5f";

    fn native() -> NativeSessionId {
        NativeSessionId::new(ID).unwrap()
    }

    #[test]
    fn an_empty_listing_leaves_the_session_free() {
        assert_eq!(busy_for(b"[]", &native()), Activity::Free);
    }

    #[test]
    fn a_listed_session_is_busy_whatever_its_status() {
        let busy = format!(r#"[{{"sessionId":"{ID}","name":"p","status":"busy"}}]"#);
        let idle = format!(r#"[{{"sessionId":"{ID}","name":"p","status":"idle"}}]"#);
        assert_eq!(busy_for(busy.as_bytes(), &native()), Activity::Busy);
        assert_eq!(busy_for(idle.as_bytes(), &native()), Activity::Busy);
    }

    #[test]
    fn another_session_does_not_hold_this_one() {
        let other = r#"[{"sessionId":"00000000-0000-4000-8000-000000000000","status":"busy"}]"#;
        assert_eq!(busy_for(other.as_bytes(), &native()), Activity::Free);
    }

    #[test]
    fn a_listing_that_cannot_be_understood_holds_the_session() {
        assert_eq!(busy_for(b"not json", &native()), Activity::Unknown);
        assert_eq!(busy_for(b"{}", &native()), Activity::Unknown);
        let no_id = r#"[{"name":"p","status":"idle"}]"#;
        assert_eq!(busy_for(no_id.as_bytes(), &native()), Activity::Unknown);
        let numeric_id = r#"[{"sessionId":42}]"#;
        assert_eq!(
            busy_for(numeric_id.as_bytes(), &native()),
            Activity::Unknown
        );
        let oversized = vec![b' '; (MAX_LISTING + 1) as usize];
        assert_eq!(busy_for(&oversized, &native()), Activity::Unknown);
    }

    #[tokio::test]
    async fn a_missing_executable_holds_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-claude");
        assert_eq!(
            check(&missing, &native(), dir.path()).await,
            Activity::Unknown
        );
    }
}
