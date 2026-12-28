//! Local protocol between the CLI and the daemon: one request and one response
//! per connection, each a big-endian `u32` length followed by that many bytes of
//! JSON.
//!
//! The server side lives in [`crate::daemon`]. The client here is synchronous so
//! that commands (and later agent hooks) need no async runtime.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Bumped when an existing message changes shape or meaning. New commands and
/// replies are additive: a daemon that lacks one rejects it as malformed.
pub const PROTOCOL_VERSION: u32 = 1;

/// Largest accepted JSON payload, checked before anything is allocated.
pub const MAX_FRAME: usize = 64 * 1024;

/// What a client may ask the daemon to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    Status,
    Stop,
    Project(ProjectRequest),
    /// From an agent's hook.
    TurnCompleted(CompletedTurn),
    /// List recorded sessions.
    Sessions,
}

/// A finished agent turn, stripped of the agent's own payload shape. The daemon
/// trusts none of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletedTurn {
    pub agent: String,
    /// The agent's own session id.
    pub session_id: String,
    /// Where the agent's session was started.
    pub start_dir: OsString,
    /// Where the agent is working now.
    pub current_dir: OsString,
}

/// A recorded session as reported by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Detachd's id, distinct from the agent's.
    pub id: String,
    pub project: String,
    pub agent: String,
    pub native_id: String,
    pub working_dir: OsString,
}

/// An operation on the project registry. The daemon validates every field.
///
/// Paths travel as `OsString`, which survives non-UTF-8 names; they must be
/// absolute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectRequest {
    Add {
        path: OsString,
        /// Defaults to the directory's name.
        name: Option<String>,
    },
    List,
    Info {
        name: String,
    },
    /// Which project, if any, owns a directory.
    Which {
        path: OsString,
    },
    Rename {
        name: String,
        new_name: String,
    },
    SetEnabled {
        name: String,
        enabled: bool,
    },
    Remove {
        name: String,
    },
}

/// A registered project as reported by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub name: String,
    pub path: OsString,
    pub enabled: bool,
    /// The directory answered in time, is readable and resolves to itself.
    pub available: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub version: u32,
    pub command: Command,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub version: u32,
    pub reply: Reply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Status(Status),
    Stopping,
    /// The projects the request concerned. For `Which`, empty if none.
    Projects(Vec<ProjectInfo>),
    /// Whether a completed turn's session was recorded. It is not when the
    /// session is outside the enabled projects, which is ordinary.
    Noted {
        recorded: bool,
    },
    /// The most recently discovered sessions and the number recorded in all.
    Sessions {
        newest: Vec<SessionInfo>,
        total: u64,
    },
    Error(String),
}

/// What the running daemon reports about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub version: String,
    pub uptime_secs: u64,
    pub schema_version: i64,
    /// For display and comparison only; lossy for non-UTF-8 paths.
    pub data_dir: String,
}

/// A frame that cannot be produced or understood.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("message of {0} bytes is outside the accepted 1 to {max} bytes", max = MAX_FRAME)]
    Length(usize),
    #[error("protocol version {0} is not the supported version {v}", v = PROTOCOL_VERSION)]
    Version(u32),
    #[error("malformed message")]
    Json(#[from] serde_json::Error),
}

/// Failure of a client call.
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// `stale_socket` means a socket file exists but nothing is listening.
    #[error("the daemon is not running")]
    NotRunning { stale_socket: bool },
    #[error("permission denied on the daemon socket; is it owned by another user?")]
    PermissionDenied,
    #[error("the daemon did not answer in time")]
    Unresponsive,
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("cannot talk to the daemon")]
    Io(#[source] io::Error),
}

/// Serializes `message` into a complete frame, length prefix included.
pub fn encode(message: &impl Serialize) -> Result<Vec<u8>, ProtocolError> {
    let payload = serde_json::to_vec(message)?;
    let header = u32::try_from(payload.len())
        .ok()
        .filter(|_| payload.len() <= MAX_FRAME)
        .ok_or(ProtocolError::Length(payload.len()))?;
    let mut frame = header.to_be_bytes().to_vec();
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Validates a received length prefix.
pub fn payload_len(header: u32) -> Result<usize, ProtocolError> {
    let len = usize::try_from(header).unwrap_or(usize::MAX);
    if len == 0 || len > MAX_FRAME {
        return Err(ProtocolError::Length(len));
    }
    Ok(len)
}

/// Parses a payload, checking the version first so that a message from another
/// release is reported as such rather than as malformed.
pub fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T, ProtocolError> {
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }
    let header: Header = serde_json::from_slice(payload)?;
    if header.version != PROTOCOL_VERSION {
        return Err(ProtocolError::Version(header.version));
    }
    Ok(serde_json::from_slice(payload)?)
}

/// Sends `command` to the daemon at `socket` and waits for its reply, giving up
/// on any single read or write after `timeout`.
pub fn call(socket: &Path, command: Command, timeout: Duration) -> Result<Reply, CallError> {
    let mut stream = UnixStream::connect(socket).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => CallError::NotRunning {
            stale_socket: false,
        },
        io::ErrorKind::ConnectionRefused => CallError::NotRunning { stale_socket: true },
        io::ErrorKind::PermissionDenied => CallError::PermissionDenied,
        _ => CallError::Io(err),
    })?;
    let request = encode(&Request {
        version: PROTOCOL_VERSION,
        command,
    })?;
    let payload = exchange(&mut stream, &request, timeout)?;
    Ok(decode::<Response>(&payload)?.reply)
}

fn exchange(
    stream: &mut UnixStream,
    request: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, CallError> {
    let failed = |err: io::Error| match err.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => CallError::Unresponsive,
        _ => CallError::Io(err),
    };
    stream.set_read_timeout(Some(timeout)).map_err(failed)?;
    stream.set_write_timeout(Some(timeout)).map_err(failed)?;
    stream.write_all(request).map_err(failed)?;
    let mut header = [0; 4];
    stream.read_exact(&mut header).map_err(failed)?;
    let mut payload = vec![0; payload_len(u32::from_be_bytes(header))?];
    stream.read_exact(&mut payload).map_err(failed)?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_round_trips() {
        let request = Request {
            version: PROTOCOL_VERSION,
            command: Command::Status,
        };
        let frame = encode(&request).unwrap();
        let (header, payload) = frame.split_at(4);
        let len = payload_len(u32::from_be_bytes(header.try_into().unwrap())).unwrap();
        assert_eq!(len, payload.len());
        assert_eq!(decode::<Request>(payload).unwrap(), request);
    }

    #[test]
    fn a_path_that_is_not_utf_8_round_trips() {
        use std::os::unix::ffi::OsStringExt;

        let request = Request {
            version: PROTOCOL_VERSION,
            command: Command::Project(ProjectRequest::Which {
                path: OsString::from_vec(b"/caf\xff".to_vec()),
            }),
        };

        let frame = encode(&request).unwrap();

        assert_eq!(decode::<Request>(&frame[4..]).unwrap(), request);
    }

    #[test]
    fn rejects_empty_and_oversized_frames() {
        assert!(payload_len(0).is_err());
        assert!(payload_len(u32::MAX).is_err());
        assert!(payload_len(MAX_FRAME as u32).is_ok());
        assert!(encode(&"x".repeat(MAX_FRAME)).is_err());
    }

    #[test]
    fn reports_another_version_even_if_the_rest_is_unknown() {
        let result = decode::<Request>(br#"{"version":2,"command":"teleport"}"#);
        assert!(matches!(result, Err(ProtocolError::Version(2))));
    }

    #[test]
    fn rejects_malformed_and_unknown_messages() {
        for payload in [
            &b"not json"[..],
            br#"{"command":"status"}"#,
            br#"{"version":1,"command":"teleport"}"#,
        ] {
            let result = decode::<Request>(payload);
            assert!(matches!(result, Err(ProtocolError::Json(_))));
        }
    }

    #[test]
    fn a_missing_socket_means_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let result = call(
            &dir.path().join("absent.sock"),
            Command::Status,
            Duration::from_secs(1),
        );
        assert!(matches!(
            result,
            Err(CallError::NotRunning {
                stale_socket: false
            })
        ));
    }
}
