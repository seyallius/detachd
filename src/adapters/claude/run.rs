//! Headless Claude Code runs: permission profiles, the command line and
//! environment, and the reading of the result. Starting and stopping the process
//! is the runner's job. Everything here is pure, so it is tested without a
//! process.
//!
//! The contract these rely on is recorded in `docs/claude-code.md`: `-p` with
//! `--output-format json` returns `session_id`, `result`, `is_error` and
//! `permission_denials`, and `--session-id` and `--resume` take a UUID.

use std::{ffi::OsString, path::Path, process::Command};

use serde::Deserialize;

use super::hook::EXECUTION_NONCE_ENV;
use crate::{
    adapters::persistence::{
        REASON_API_ERROR, REASON_PERMISSION_DENIED, REASON_SESSION_EXISTS, REASON_SESSION_MISSING,
    },
    domain::NativeSessionId,
};

/// Permission profile of a managed run (Architecture §4.1). Each one is a
/// ceiling on the built-in tools, not a filesystem sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    ReadOnly,
    #[default]
    Edit,
    /// Adds `Bash`, so the run can change anything the owner's account can.
    Full,
}

impl Profile {
    /// The tool ceiling, also the allow set. Passed as `--tools` and
    /// `--allowedTools` so that a run never reaches a tool outside its profile.
    pub fn tools(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read,Glob,Grep",
            Self::Edit => "Read,Glob,Grep,Write,Edit",
            Self::Full => "Read,Glob,Grep,Write,Edit,Bash",
        }
    }
}

/// Inherited variables that describe the Claude Code process Detachd runs inside:
/// its session, entrypoint, messaging channel and parent process. Removed by name,
/// so the run does not believe it belongs to that session. API keys, the
/// configuration directory and OAuth tokens are kept, since the run must
/// authenticate as the owner normally would.
const SCRUBBED_ENV: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_AGENT_SDK_VERSION",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_STARTUP_FAILURE_RESULTS",
    "CLAUDE_ENV_FILE",
    "CLAUDE_PID",
    "CLAUDE_PROJECT_DIR",
];

/// One managed run, as far as the command line is concerned.
#[derive(Debug, Clone, Copy)]
pub struct Run<'a> {
    pub native: &'a NativeSessionId,
    /// `--resume` an existing native session, rather than creating one.
    pub resume: bool,
    pub profile: Profile,
    /// The execution's marker, given to the process so its hooks can recognise it.
    pub nonce: &'a str,
}

/// The arguments of a run. The prompt is written to standard input, not passed
/// here, so it cannot be read as a flag and is not limited by argument size. The
/// session id comes last, so no variadic flag can take it as a value. Callers must
/// have checked it with [`is_session_uuid`]: a UUID never begins with `-`, so it
/// cannot be read as an option.
pub fn arguments(run: Run<'_>) -> Vec<OsString> {
    let session = if run.resume {
        "--resume"
    } else {
        "--session-id"
    };
    [
        "-p",
        "--output-format",
        "json",
        // Explicit, so that a `defaultMode` in the owner's settings cannot turn a
        // remote run into a bypassing one. Anything not allowed is denied.
        "--permission-mode",
        "dontAsk",
        "--permission-prompts",
        "none",
        "--tools",
        run.profile.tools(),
        "--allowedTools",
        run.profile.tools(),
        // Only the MCP servers passed with --mcp-config run, so neither the project's
        // .mcp.json nor the owner's user-scope servers can add tools beyond the profile.
        // Checked in isolated mock-model runs: without it both kinds of server started.
        "--strict-mcp-config",
        session,
        run.native.as_str(),
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

/// Whether a native session id is a canonical lower-case hyphenated UUID, which is
/// the only form Claude Code issues. Anything else is refused before a run starts,
/// so an id can never be read as an option.
pub fn is_session_uuid(native: &NativeSessionId) -> bool {
    uuid::Uuid::parse_str(native.as_str())
        .is_ok_and(|parsed| parsed.hyphenated().to_string() == native.as_str())
}

/// Claude Code in `dir` with the parent session's variables removed. Its arguments
/// and standard streams are the caller's.
pub fn scrubbed(binary: &Path, dir: &Path) -> Command {
    let mut command = Command::new(binary);
    command.current_dir(dir);
    for name in SCRUBBED_ENV {
        command.env_remove(name);
    }
    command
}

/// The command for a run in `dir`, with the scrubbed environment and the marker
/// set. Standard streams are left to the caller.
pub fn command(binary: &Path, run: Run<'_>, dir: &Path) -> Command {
    let mut command = scrubbed(binary, dir);
    command
        .args(arguments(run))
        .env(EXECUTION_NONCE_ENV, run.nonce);
    command
}

/// How the process ended, from its exit status alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Success,
    Failure,
}

/// What a run's result says about what happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The turn finished and reported its result.
    Completed { reply: String },
    /// The turn finished, but `denied` tool calls were refused. Not a success.
    PermissionDenied { reply: String, denied: usize },
    /// Claude Code reported an API error. The reply text is not kept, since it can
    /// echo request details.
    ApiError,
    /// The process failed, and there is no result that names this session.
    /// Nothing was observed to have changed.
    Failed { reason: &'static str },
    /// The process ended with output that cannot be matched to this session, or
    /// that cannot be read after a successful exit. What it did is unknown.
    Uncertain { reason: &'static str },
}

#[derive(Deserialize)]
struct Reported {
    subtype: Option<String>,
    is_error: Option<bool>,
    session_id: Option<String>,
    result: Option<String>,
    #[serde(default)]
    permission_denials: Option<Vec<serde_json::Value>>,
}

/// Classifies a finished run. `stdout` is what was kept of standard output;
/// `truncated` says that more was produced and dropped. `stderr` is read for the
/// two session refusals and is never kept.
pub fn classify(
    exit: Exit,
    stdout: &[u8],
    truncated: bool,
    stderr: &[u8],
    native: &NativeSessionId,
) -> Verdict {
    // Claude Code refuses a session it cannot create or resume with a plain message
    // and no result. Those are facts about the session, not about the run.
    // The refusal must be the whole of standard output and name this session, so
    // that an unrelated "already in use" (a port, say) cannot override a result.
    if exit == Exit::Failure && stdout.iter().all(u8::is_ascii_whitespace) {
        let exists = format!("Session ID {} is already in use", native.as_str());
        let missing = format!("No conversation found with session ID: {}", native.as_str());
        if contains(stderr, exists.as_bytes()) {
            return Verdict::Failed {
                reason: REASON_SESSION_EXISTS,
            };
        }
        if contains(stderr, missing.as_bytes()) {
            return Verdict::Failed {
                reason: REASON_SESSION_MISSING,
            };
        }
    }
    // Output that was cut or could not be read to its end cannot be classified. After
    // a successful exit the run may have changed things, so it is uncertain.
    if truncated {
        return match exit {
            Exit::Success => Verdict::Uncertain {
                reason: "output_incomplete",
            },
            Exit::Failure => Verdict::Failed {
                reason: "output_incomplete",
            },
        };
    }
    let Ok(result) = serde_json::from_slice::<Reported>(stdout) else {
        return match exit {
            Exit::Success => Verdict::Uncertain {
                reason: "malformed_output",
            },
            Exit::Failure => Verdict::Failed {
                reason: "process_failed",
            },
        };
    };
    // A result for another session means this run's identity cannot be trusted.
    if result.session_id.as_deref() != Some(native.as_str()) {
        return Verdict::Uncertain {
            reason: "session_mismatch",
        };
    }
    let reply = result.result.unwrap_or_default();
    if result.is_error == Some(true) {
        return Verdict::ApiError;
    }
    if let Some(denials) = result
        .permission_denials
        .filter(|denials| !denials.is_empty())
    {
        return Verdict::PermissionDenied {
            reply,
            denied: denials.len(),
        };
    }
    match (exit, result.subtype.as_deref()) {
        (Exit::Success, Some("success")) => Verdict::Completed { reply },
        (Exit::Success, _) => Verdict::Uncertain {
            reason: "unrecognised_result",
        },
        (Exit::Failure, _) => Verdict::Failed {
            reason: "process_failed",
        },
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The failure reason a verdict is settled under, when it is a failure.
pub fn failure_reason(verdict: &Verdict) -> Option<&'static str> {
    match verdict {
        Verdict::PermissionDenied { .. } => Some(REASON_PERMISSION_DENIED),
        Verdict::ApiError => Some(REASON_API_ERROR),
        Verdict::Failed { reason } => Some(*reason),
        Verdict::Completed { .. } | Verdict::Uncertain { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    const ID: &str = "3f1c5a2e-8d4b-4c6a-9e7f-0a1b2c3d4e5f";
    const NATIVE_ID: &str = ID;

    fn native() -> NativeSessionId {
        NativeSessionId::new(ID).unwrap()
    }

    fn run(resume: bool, profile: Profile) -> Run<'static> {
        static NATIVE: std::sync::OnceLock<NativeSessionId> = std::sync::OnceLock::new();
        let native = NATIVE.get_or_init(native);
        Run {
            native,
            resume,
            profile,
            nonce: "nonce-1",
        }
    }

    fn strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect()
    }

    #[test]
    fn a_new_session_is_created_under_its_stored_id_with_an_explicit_ceiling() {
        assert_eq!(
            strings(arguments(run(false, Profile::Edit))),
            [
                "-p",
                "--output-format",
                "json",
                "--permission-mode",
                "dontAsk",
                "--permission-prompts",
                "none",
                "--tools",
                "Read,Glob,Grep,Write,Edit",
                "--allowedTools",
                "Read,Glob,Grep,Write,Edit",
                "--strict-mcp-config",
                "--session-id",
                ID,
            ]
        );
    }

    #[test]
    fn only_a_canonical_uuid_is_accepted_as_a_native_session_id() {
        let accepted = |text: &str| is_session_uuid(&NativeSessionId::new(text).unwrap());
        assert!(accepted(ID));
        assert!(!accepted("--dangerously-skip-permissions"));
        assert!(!accepted("-p"));
        assert!(!accepted(&ID.to_uppercase()));
        assert!(!accepted(&format!("{{{ID}}}")));
        assert!(!accepted(&ID.replace('-', "")));
    }

    #[test]
    fn an_existing_session_is_resumed_and_never_created_again() {
        let args = strings(arguments(run(true, Profile::ReadOnly)));
        assert!(args.contains(&"--resume".to_owned()));
        assert!(!args.contains(&"--session-id".to_owned()));
        assert_eq!(args.last().map(String::as_str), Some(ID));
    }

    #[test]
    fn the_profiles_are_nested_ceilings_and_never_bypass_permissions() {
        assert_eq!(Profile::ReadOnly.tools(), "Read,Glob,Grep");
        assert_eq!(Profile::Edit.tools(), "Read,Glob,Grep,Write,Edit");
        assert_eq!(Profile::Full.tools(), "Read,Glob,Grep,Write,Edit,Bash");
        for profile in [Profile::ReadOnly, Profile::Edit, Profile::Full] {
            let args = strings(arguments(run(false, profile)));
            assert!(!args.iter().any(|arg| arg.contains("bypass")));
            assert!(!args.iter().any(|arg| arg.contains("dangerously")));
            assert!(
                !args
                    .iter()
                    .any(|arg| arg == "--bare" || arg == "--restricted")
            );
        }
    }

    #[test]
    fn the_default_profile_is_edit_and_the_names_are_read_from_config() {
        assert_eq!(Profile::default(), Profile::Edit);
        let parsed: Vec<Profile> = ["read-only", "edit", "full"]
            .into_iter()
            .map(|name| serde_json::from_value(serde_json::Value::from(name)).unwrap())
            .collect();
        assert_eq!(parsed, [Profile::ReadOnly, Profile::Edit, Profile::Full]);
        assert!(serde_json::from_value::<Profile>("bypass".into()).is_err());
    }

    #[test]
    fn the_command_carries_the_marker_and_scrubs_the_parent_session() {
        let command = command(
            Path::new("/usr/bin/claude"),
            run(false, Profile::Edit),
            Path::new("/w"),
        );
        let envs: Vec<(OsString, Option<OsString>)> = command
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
            .collect();
        assert!(envs.contains(&(
            OsString::from(EXECUTION_NONCE_ENV),
            Some(OsString::from("nonce-1"))
        )));
        assert!(envs.contains(&(OsString::from("CLAUDE_CODE_ENTRYPOINT"), None)));
        assert!(envs.contains(&(OsString::from("CLAUDE_CODE_MESSAGING_TOKEN"), None)));
        // Credentials and configuration are inherited, not removed.
        assert!(
            !envs
                .iter()
                .any(|(key, _)| key == OsStr::new("ANTHROPIC_API_KEY"))
        );
        assert!(
            !envs
                .iter()
                .any(|(key, _)| key == OsStr::new("CLAUDE_CONFIG_DIR"))
        );
        assert_eq!(command.get_current_dir(), Some(Path::new("/w")));
    }

    fn result_json(body: &str) -> Vec<u8> {
        format!(r#"{{"type":"result",{body}}}"#).into_bytes()
    }

    #[test]
    fn a_finished_turn_of_this_session_is_completed_with_its_reply() {
        let out = result_json(&format!(
            r#""subtype":"success","is_error":false,"session_id":"{ID}","result":"Hi","permission_denials":[]"#
        ));
        assert_eq!(
            classify(Exit::Success, &out, false, b"", &native()),
            Verdict::Completed {
                reply: "Hi".to_owned()
            }
        );
    }

    #[test]
    fn denied_tool_calls_are_not_a_success_even_on_exit_zero() {
        let out = result_json(&format!(
            r#""subtype":"success","is_error":false,"session_id":"{ID}","result":"Could not write","permission_denials":[{{"tool_name":"Write"}}]"#
        ));
        assert_eq!(
            classify(Exit::Success, &out, false, b"", &native()),
            Verdict::PermissionDenied {
                reply: "Could not write".to_owned(),
                denied: 1,
            }
        );
        assert_eq!(
            failure_reason(&Verdict::PermissionDenied {
                reply: String::new(),
                denied: 1,
            }),
            Some(REASON_PERMISSION_DENIED)
        );
    }

    #[test]
    fn an_api_error_is_reported_as_one_and_keeps_no_reply_text() {
        let out = result_json(&format!(
            r#""subtype":"success","is_error":true,"session_id":"{ID}","result":"request echoed here""#
        ));
        assert_eq!(
            classify(Exit::Failure, &out, false, b"", &native()),
            Verdict::ApiError
        );
    }

    #[test]
    fn a_result_for_another_session_is_uncertain() {
        let other = result_json(
            r#""subtype":"success","is_error":false,"session_id":"00000000-0000-4000-8000-000000000000","result":"x""#,
        );
        assert_eq!(
            classify(Exit::Success, &other, false, b"", &native()),
            Verdict::Uncertain {
                reason: "session_mismatch"
            }
        );
    }

    #[test]
    fn unreadable_output_is_uncertain_after_success_and_failed_after_failure() {
        assert_eq!(
            classify(Exit::Success, b"not json", false, b"", &native()),
            Verdict::Uncertain {
                reason: "malformed_output"
            }
        );
        assert_eq!(
            classify(Exit::Failure, b"", false, b"", &native()),
            Verdict::Failed {
                reason: "process_failed"
            }
        );
    }

    #[test]
    fn output_that_was_cut_is_never_read_as_a_result() {
        let out = result_json(&format!(
            r#""subtype":"success","is_error":false,"session_id":"{ID}","result":"Hi""#
        ));
        assert_eq!(
            classify(Exit::Success, &out, true, b"", &native()),
            Verdict::Uncertain {
                reason: "output_incomplete"
            }
        );
        assert_eq!(
            classify(Exit::Failure, &out, true, b"", &native()),
            Verdict::Failed {
                reason: "output_incomplete"
            }
        );
    }

    #[test]
    fn an_unrecognised_subtype_after_success_is_uncertain_not_completed() {
        let out = result_json(&format!(
            r#""subtype":"error_max_turns","is_error":false,"session_id":"{ID}","result":"""#
        ));
        assert_eq!(
            classify(Exit::Success, &out, false, b"", &native()),
            Verdict::Uncertain {
                reason: "unrecognised_result"
            }
        );
    }

    #[test]
    fn claude_code_session_refusals_on_stderr_are_settled_as_facts_about_the_session() {
        assert_eq!(
            classify(
                Exit::Failure,
                b"",
                false,
                format!("Error: Session ID {NATIVE_ID} is already in use.\n").as_bytes(),
                &native()
            ),
            Verdict::Failed {
                reason: REASON_SESSION_EXISTS
            }
        );
        assert_eq!(
            classify(
                Exit::Failure,
                b"",
                false,
                format!("No conversation found with session ID: {NATIVE_ID}").as_bytes(),
                &native()
            ),
            Verdict::Failed {
                reason: REASON_SESSION_MISSING
            }
        );
        // A port conflict, or a refusal for another session, is not this run's refusal.
        assert!(!matches!(
            classify(
                Exit::Failure,
                b"",
                false,
                b"listen: address already in use",
                &native()
            ),
            Verdict::Failed {
                reason: REASON_SESSION_EXISTS
            }
        ));
        // The same text after a clean exit is not a refusal.
        assert!(!matches!(
            classify(Exit::Success, b"", false, b"already in use", &native()),
            Verdict::Failed { .. }
        ));
    }
}
