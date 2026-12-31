//! Local protocol between the CLI and the daemon: one request and one response
//! per connection, each a big-endian `u32` length followed by that many bytes of
//! JSON.
//!
//! The server side lives in [`crate::daemon`]. The client here is synchronous so
//! that commands (and later agent hooks) need no async runtime.

use std::{
    ffi::OsString,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Bumped when an existing message changes shape or meaning. New commands and
/// replies are additive: a daemon that lacks one rejects it as malformed.
pub const PROTOCOL_VERSION: u32 = 1;

/// Largest JSON payload of a response, and of an ordinary request. Checked before
/// anything is allocated. Replies stay this size because older clients accept no
/// larger one.
pub const MAX_FRAME: usize = 64 * 1024;

/// Largest request payload. Only a completed turn needs more than `MAX_FRAME`,
/// because its reply text may be up to the notification limit and JSON escapes
/// it. A daemon reads a request above `MAX_FRAME` only while holding one of its
/// large-request permits; see the daemon's `exchange`.
pub const MAX_REQUEST_FRAME: usize = 4 * 1024 * 1024;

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
    /// What the daemon supports. Answered without the database, so it stays quick
    /// even when the database is busy. Clients ask before sending a newer request.
    Capabilities,
    /// A completed turn with its reply. The daemon records the session and queues
    /// the notification in one transaction. Only sent to a daemon whose
    /// capabilities say `completions`.
    Completion(Completion),
    /// Turns notifications on or off for every project. Off discards what waits.
    SetNotifications {
        enabled: bool,
    },
    /// Turns notifications on or off for one project. Off discards what waits for it.
    SetProjectNotifications {
        name: String,
        enabled: bool,
    },
}

/// A completed turn and its reply, as the hook sends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completion {
    pub turn: CompletedTurn,
    /// How many background tasks the agent reports as in flight. Only the count
    /// travels, never their descriptions.
    pub background_tasks: u32,
    pub reply: ReplyText,
    /// The marker Detachd gave a managed execution's process, if this turn was
    /// run by one. The daemon suppresses the turn's notification only when it
    /// matches a live execution of the same session. Absent for other turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_nonce: Option<String>,
}

/// The reply text of a completed turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplyText {
    /// The agent gave no reply text, or it was not a string.
    Absent,
    Text {
        text: String,
    },
    /// Not sent, because it is too large to transmit even after JSON escaping.
    /// `bytes` is the length the agent produced. The daemon queues a notice in its
    /// place, so the owner learns that the reply exists.
    Omitted {
        bytes: u64,
        reason: OmissionReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OmissionReason {
    TooLargeToTransmit,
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
    /// The project's own notification preference, read by the listing that
    /// produced this entry. `None` where a reply does not read it, and from an
    /// older daemon, which omits the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notifications: Option<bool>,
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
    Capabilities(Capabilities),
    /// What became of a completed turn.
    Completed(CompletionReport),
    /// The global preference, after a change.
    Notifications {
        enabled: bool,
    },
    /// A project's preference after a change, with the global one, so that a
    /// project turned on under a global mute can say so.
    ProjectNotifications(ProjectNotifications),
    Error(String),
}

/// One project's notification preference, and the global preference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectNotifications {
    pub name: String,
    pub enabled: bool,
    pub global: bool,
}

/// What the daemon did with a completed turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionReport {
    /// Whether the session was recorded. It is not for a project that is disabled
    /// or not registered, which is ordinary.
    pub recorded: bool,
    pub notification: NotificationOutcome,
}

/// The fate of a completed turn's notification. Nothing here includes content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationOutcome {
    Queued,
    /// Queued as a notice in place of `bytes` of reply text that was left out.
    QueuedOmitted {
        bytes: u64,
    },
    Skipped(SkipReason),
    /// Refused by the queue's limits, with the reason. The session is recorded.
    Refused(String),
}

/// Why a notification was not queued, when that is expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The turn is outside an enabled project.
    NotAuthorized,
    /// Muted globally or for the project.
    Muted,
    /// Messaging is not configured.
    NotConfigured,
    /// Messaging is configured, but its token is missing or invalid.
    CredentialsUnavailable,
    /// The turn was run by a Detachd execution, whose own outcome is what the owner
    /// is told, so the completion notification is not sent.
    Managed,
}

/// What the running daemon supports. A field a daemon does not know is absent,
/// so a missing capability reads as unsupported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// Accepts a completed turn with its reply text.
    pub completions: bool,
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
    /// The global notification preference. Absent from a daemon that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notifications: Option<bool>,
    /// The sender and its queue. Absent from a daemon that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryStatus>,
}

/// What the sender is doing. Carries no token, notification content or provider
/// error text: every reason is a fixed text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DeliveryState {
    /// No destination is configured, so nothing is sent.
    Unconfigured,
    /// The token file cannot be read or holds no valid token. Retried.
    CredentialsUnavailable,
    /// Verifying the bot and chat; `attempts` have failed so far. `reason` is the
    /// fixed status text of the last failed attempt, when there was one.
    Connecting {
        attempts: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Connected, and no send has failed since the last accepted message.
    Ready,
    /// Connected, but sends keep failing: `failures` in a row.
    Backoff { failures: u32 },
    /// The bot refused a send. Shown until a message is accepted.
    Paused,
    /// Stopped by itself. A restart resumes sending.
    Failed { reason: String },
}

/// The sender's state, with its queue when the database answered in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryStatus {
    pub state: DeliveryState,
    /// Counted for the destination the sender uses. Absent when the database did
    /// not answer in time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueStatus>,
}

/// Waiting notifications, by how they are held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueStatus {
    /// Waiting for the destination the sender uses.
    pub pending: i64,
    /// Waiting for another destination, or for any destination when none is usable.
    pub held: i64,
    pub failed: i64,
}

/// A frame that cannot be produced or understood.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("message of {0} bytes is outside the accepted size")]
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

/// Serializes a response, or any message of at most `MAX_FRAME`, into a frame.
pub fn encode(message: &impl Serialize) -> Result<Vec<u8>, ProtocolError> {
    encode_within(message, MAX_FRAME)
}

/// Serializes a request into a frame. Requests may be larger than responses, up to
/// `MAX_REQUEST_FRAME`.
pub fn encode_request(message: &impl Serialize) -> Result<Vec<u8>, ProtocolError> {
    encode_within(message, MAX_REQUEST_FRAME)
}

fn encode_within(message: &impl Serialize, max: usize) -> Result<Vec<u8>, ProtocolError> {
    let payload = serde_json::to_vec(message)?;
    let header = u32::try_from(payload.len())
        .ok()
        .filter(|_| payload.len() <= max)
        .ok_or(ProtocolError::Length(payload.len()))?;
    let mut frame = header.to_be_bytes().to_vec();
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// The payload size a request for `command` would have, if it fits the request
/// limit. Measured without framing, so a client can shrink a request it cannot
/// send before it connects.
pub fn request_size(command: &Command) -> Result<usize, ProtocolError> {
    #[derive(Serialize)]
    struct Borrowed<'a> {
        version: u32,
        command: &'a Command,
    }
    let payload = serde_json::to_vec(&Borrowed {
        version: PROTOCOL_VERSION,
        command,
    })?;
    checked_len(
        u32::try_from(payload.len()).unwrap_or(u32::MAX),
        MAX_REQUEST_FRAME,
    )
}

/// Validates the length prefix of a response.
pub fn payload_len(header: u32) -> Result<usize, ProtocolError> {
    checked_len(header, MAX_FRAME)
}

/// Validates the length prefix of a request. The caller decides whether it may
/// read a request this large; see `MAX_REQUEST_FRAME`.
pub fn request_len(header: u32) -> Result<usize, ProtocolError> {
    checked_len(header, MAX_REQUEST_FRAME)
}

fn checked_len(header: u32, max: usize) -> Result<usize, ProtocolError> {
    let len = usize::try_from(header).unwrap_or(usize::MAX);
    if len == 0 || len > max {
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
    let request = encode_request(&Request {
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
    fn requests_may_exceed_responses_up_to_the_request_limit() {
        assert!(request_len(MAX_FRAME as u32 + 1).is_ok());
        assert!(request_len(MAX_REQUEST_FRAME as u32).is_ok());
        assert!(request_len(MAX_REQUEST_FRAME as u32 + 1).is_err());
        assert!(payload_len(MAX_FRAME as u32 + 1).is_err());

        let large = "x".repeat(MAX_FRAME + 1);
        assert!(encode(&large).is_err(), "responses keep the small limit");
        assert!(encode_request(&large).is_ok());
    }

    #[test]
    fn a_capability_reply_round_trips() {
        let reply = Response {
            version: PROTOCOL_VERSION,
            reply: Reply::Capabilities(Capabilities { completions: true }),
        };
        let frame = encode(&reply).unwrap();
        assert_eq!(decode::<Response>(&frame[4..]).unwrap(), reply);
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
