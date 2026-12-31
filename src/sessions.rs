//! Sessions, discovered from what agents report, and the notifications of their
//! completed turns.
//!
//! An agent's report is untrusted input. A turn is recorded only if the session
//! was started in a project that is registered and enabled, and the agent is not
//! at that moment inside a disabled one. Directories are resolved on disk here,
//! and the destination is read from the token file here: neither happens inside
//! a database transaction.

use std::path::Path;

use tokio::sync::OwnedSemaphorePermit;

use crate::{
    adapters::{
        persistence::{
            Notice, Queueing, Route, StoreError, StoredSession, TurnRecord, Worker, WorkerError,
        },
        telegram::{self, settings::TelegramSettings},
    },
    completion::{Omission, OwnedBody},
    domain::{AbsolutePath, AgentKind, DomainError, NativeSession, NativeSessionId},
    ipc::{
        CompletedTurn, Completion, CompletionReport, NotificationOutcome, OmissionReason, Reply,
        ReplyText, SessionInfo, SkipReason,
    },
    outbox::now_ms,
    projects::{Directories, ProjectError},
    service::with_causes,
};

/// Sessions returned by one `session list`.
const LISTED: u32 = 25;

#[derive(Debug, thiserror::Error)]
enum SessionError {
    #[error("the agent's report is invalid")]
    Invalid(#[from] DomainError),
    #[error(transparent)]
    Directory(#[from] ProjectError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
}

/// The messaging settings that decide where a completed turn's notification goes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Messaging<'a> {
    pub settings: Option<&'a TelegramSettings>,
    pub token_file: &'a Path,
}

/// Records the session of a completed turn if its directories allow it.
pub(crate) async fn record(
    database: &Worker,
    directories: &Directories,
    turn: CompletedTurn,
) -> Reply {
    match try_record(database, directories, turn).await {
        Ok(recorded) => Reply::Noted { recorded },
        Err(error) => Reply::Error(with_causes(&error)),
    }
}

async fn try_record(
    database: &Worker,
    directories: &Directories,
    turn: CompletedTurn,
) -> Result<bool, SessionError> {
    let (agent, native, start_dir, current_dir) = locate(directories, turn).await?;
    let record = TurnRecord {
        agent,
        native,
        start_dir,
        current_dir,
        notice: None,
        execution_nonce: None,
        now_ms: now_ms(),
    };
    let outcome = database.run(move |db| db.record_turn(record)).await??;
    Ok(outcome.recorded)
}

/// Records a completed turn and its notification, and reports what became of
/// the notification.
/// Records a completed turn and queues its notification. `permit` is a large-request
/// permit, released when the database job ends. A job runs to completion even when
/// the caller has given up, and it holds the request's body, so the permit must
/// outlive the caller, not the request.
pub(crate) async fn complete(
    database: &Worker,
    directories: &Directories,
    messaging: Messaging<'_>,
    completion: Completion,
    permit: Option<OwnedSemaphorePermit>,
) -> Reply {
    match try_complete(database, directories, messaging, completion, permit).await {
        Ok(report) => Reply::Completed(report),
        Err(error) => Reply::Error(with_causes(&error)),
    }
}

async fn try_complete(
    database: &Worker,
    directories: &Directories,
    messaging: Messaging<'_>,
    completion: Completion,
    permit: Option<OwnedSemaphorePermit>,
) -> Result<CompletionReport, SessionError> {
    let Completion {
        turn,
        background_tasks,
        reply,
        execution_nonce,
    } = completion;
    let (agent, native, start_dir, current_dir) = locate(directories, turn).await?;
    let record = TurnRecord {
        agent,
        native,
        start_dir,
        current_dir,
        notice: Some(Notice {
            route: route(messaging).await,
            body: body(reply),
            background_tasks,
        }),
        execution_nonce,
        now_ms: now_ms(),
    };
    // The permit is released when the job ends, not when the caller gives up: a job
    // runs to completion, and it holds the request's body until then.
    let outcome = database
        .run(move |db| {
            let _permit = permit;
            db.record_turn(record)
        })
        .await??;
    Ok(CompletionReport {
        recorded: outcome.recorded,
        notification: outcome.queueing.map_or(
            NotificationOutcome::Skipped(SkipReason::NotAuthorized),
            notification,
        ),
    })
}

/// Parses the agent's report and resolves both directories on disk.
async fn locate(
    directories: &Directories,
    turn: CompletedTurn,
) -> Result<(AgentKind, NativeSession, AbsolutePath, AbsolutePath), SessionError> {
    let agent = turn.agent.parse::<AgentKind>()?;
    let native = NativeSession {
        agent,
        id: NativeSessionId::new(turn.session_id)?,
    };
    let start_dir = directories.canonical(Path::new(&turn.start_dir)).await?;
    // Resolved too, so that a symlink cannot hide a disabled project.
    let current_dir = if turn.current_dir == turn.start_dir {
        start_dir.clone()
    } else {
        directories.canonical(Path::new(&turn.current_dir)).await?
    };
    Ok((agent, native, start_dir, current_dir))
}

/// Chooses the route before the transaction. Reading the token file is the only
/// I/O, and it runs on the blocking pool.
async fn route(messaging: Messaging<'_>) -> Route {
    match messaging.settings {
        None => Route::NotConfigured,
        Some(settings) => match telegram::bind(settings, messaging.token_file).await {
            Ok(destination) => Route::Bound(destination),
            Err(_) => Route::CredentialsUnavailable,
        },
    }
}

fn body(reply: ReplyText) -> OwnedBody {
    match reply {
        ReplyText::Absent => OwnedBody::Text(String::new()),
        ReplyText::Text { text } => OwnedBody::Text(text),
        ReplyText::Omitted { bytes, reason } => OwnedBody::Omitted {
            bytes,
            reason: match reason {
                OmissionReason::TooLargeToTransmit => Omission::TooLargeToSend,
            },
        },
    }
}

fn notification(queueing: Queueing) -> NotificationOutcome {
    match queueing {
        Queueing::Queued => NotificationOutcome::Queued,
        Queueing::QueuedOmitted { bytes } => NotificationOutcome::QueuedOmitted { bytes },
        Queueing::Muted => NotificationOutcome::Skipped(SkipReason::Muted),
        Queueing::NotConfigured => NotificationOutcome::Skipped(SkipReason::NotConfigured),
        Queueing::CredentialsUnavailable => {
            NotificationOutcome::Skipped(SkipReason::CredentialsUnavailable)
        }
        Queueing::NotAuthorized => NotificationOutcome::Skipped(SkipReason::NotAuthorized),
        Queueing::Managed => NotificationOutcome::Skipped(SkipReason::Managed),
        Queueing::Refused(reason) => NotificationOutcome::Refused(reason),
    }
}

/// The most recently discovered sessions.
pub(crate) async fn list(database: &Worker) -> Reply {
    match database.run(|db| db.newest_sessions(LISTED)).await {
        Ok(Ok((sessions, total))) => Reply::Sessions {
            newest: sessions.into_iter().map(info).collect(),
            total,
        },
        Ok(Err(error)) => Reply::Error(with_causes(&error)),
        Err(error) => Reply::Error(error.to_string()),
    }
}

fn info(session: StoredSession) -> SessionInfo {
    SessionInfo {
        id: session.id.to_string(),
        project: session.project.as_str().to_owned(),
        agent: session.native.agent.as_str().to_owned(),
        native_id: session.native.id.as_str().to_owned(),
        working_dir: session.working_dir.as_path().as_os_str().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
        time::Duration,
    };

    use rusqlite::types::Value;

    use super::*;
    use crate::{
        adapters::persistence::Database,
        adapters::telegram::settings::{ApiEndpoint, ChatId, Format},
        domain::{AbsolutePath, Project, ProjectId, ProjectName},
    };

    /// `work` enabled, with `work/private` disabled inside it.
    struct Fixture {
        runtime: tokio::runtime::Runtime,
        database: Worker,
        root: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let mut database = Database::open(&root.join("detachd.db")).unwrap();
            for (name, relative, enabled) in [
                ("work", "work", true),
                ("private", "work/private", false),
                ("other", "other", true),
            ] {
                fs::create_dir_all(root.join(relative)).unwrap();
                let project = Project {
                    id: ProjectId::random(),
                    name: ProjectName::new(name).unwrap(),
                    path: AbsolutePath::new(root.join(relative)).unwrap(),
                    enabled,
                };
                database.add_project(&project).unwrap();
            }
            fs::create_dir_all(root.join("work/src")).unwrap();
            fs::create_dir_all(root.join("unregistered")).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            Self {
                runtime,
                database: Worker::spawn(database).unwrap(),
                root,
                _dir: dir,
            }
        }

        fn turn(&self, native_id: &str, start: &str, current: &str) -> Reply {
            let turn = CompletedTurn {
                agent: "claude".to_owned(),
                session_id: native_id.to_owned(),
                start_dir: self.root.join(start).into(),
                current_dir: self.root.join(current).into(),
            };
            let directories = Directories::default();
            self.runtime
                .block_on(record(&self.database, &directories, turn))
        }

        /// Native id, project and directory of each session, newest first.
        fn sessions(&self) -> Vec<(String, String, PathBuf)> {
            let Reply::Sessions { newest, .. } = self.runtime.block_on(list(&self.database)) else {
                panic!("expected sessions");
            };
            newest
                .into_iter()
                .map(|s| (s.native_id, s.project, s.working_dir.into()))
                .collect()
        }

        fn expected(&self, native_id: &str, project: &str, dir: &str) -> (String, String, PathBuf) {
            (
                native_id.to_owned(),
                project.to_owned(),
                self.root.join(dir),
            )
        }
    }

    /// Telegram settings for a destination that is never contacted in these tests.
    fn telegram_settings() -> TelegramSettings {
        TelegramSettings {
            api_url: ApiEndpoint::try_from("https://api.telegram.org".to_owned()).unwrap(),
            chat_id: ChatId::try_from(42).unwrap(),
            format: Format::Plain,
        }
    }

    const TOKEN: &str = "123:SECRET-test-token";

    impl Fixture {
        /// Writes a valid token file in the fixture's directory, readable only by
        /// its owner.
        fn token_file(&self) -> PathBuf {
            let path = self.root.join("telegram.token");
            fs::write(&path, TOKEN).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            path
        }

        /// Records a completed turn with its notification, with messaging settings
        /// and a token file given by the caller.
        fn complete(
            &self,
            native_id: &str,
            start: &str,
            current: &str,
            reply: ReplyText,
            settings: Option<&TelegramSettings>,
            token_file: &Path,
        ) -> Reply {
            let completion = Completion {
                execution_nonce: None,
                turn: CompletedTurn {
                    agent: "claude".to_owned(),
                    session_id: native_id.to_owned(),
                    start_dir: self.root.join(start).into(),
                    current_dir: self.root.join(current).into(),
                },
                background_tasks: 0,
                reply,
            };
            let messaging = Messaging {
                settings,
                token_file,
            };
            self.runtime.block_on(complete(
                &self.database,
                &Directories::default(),
                messaging,
                completion,
                None,
            ))
        }

        /// Completes a turn with working messaging, bound to a valid token.
        fn complete_ok(&self, native_id: &str, start: &str, reply: &str) -> Reply {
            let settings = telegram_settings();
            let token = self.token_file();
            self.complete(
                native_id,
                start,
                start,
                ReplyText::Text {
                    text: reply.to_owned(),
                },
                Some(&settings),
                &token,
            )
        }

        /// Reads the first column of every row, in the order the query gives, as text.
        fn column(&self, sql: &'static str) -> Vec<String> {
            self.runtime
                .block_on(self.database.run(move |db| {
                    let mut statement = db.connection().prepare(sql).unwrap();
                    statement
                        .query_map([], |row| {
                            Ok(match row.get::<_, Value>(0)? {
                                Value::Integer(number) => number.to_string(),
                                Value::Text(text) => text,
                                other => format!("{other:?}"),
                            })
                        })
                        .unwrap()
                        .map(Result::unwrap)
                        .collect::<Vec<_>>()
                }))
                .unwrap()
        }

        fn disable(&self, project: &str) {
            let name = ProjectName::new(project).unwrap();
            self.runtime
                .block_on(self.database.run(move |db| {
                    db.set_project_enabled(&name, false).unwrap();
                }))
                .unwrap();
        }

        /// The stored id of a project, as the outbox records it.
        fn project_id(&self, project: &str) -> String {
            self.column(match project {
                "work" => "SELECT id FROM projects WHERE name = 'work'",
                _ => "SELECT id FROM projects WHERE name = 'other'",
            })[0]
                .clone()
        }

        fn mute(&self, project: &str, enabled: bool) {
            let name = ProjectName::new(project).unwrap();
            self.runtime
                .block_on(self.database.run(move |db| {
                    db.set_project_notifications(&name, enabled).unwrap();
                }))
                .unwrap();
        }
    }

    fn completed(reply: Reply) -> CompletionReport {
        match reply {
            Reply::Completed(report) => report,
            other => panic!("expected a completion report, got {other:?}"),
        }
    }

    const RECORDED: Reply = Reply::Noted { recorded: true };
    const IGNORED: Reply = Reply::Noted { recorded: false };

    #[test]
    fn records_the_starting_directory_once_however_often_it_is_reported() {
        let fixture = Fixture::new();

        // The agent has since moved into a subdirectory, then out altogether.
        assert_eq!(fixture.turn("n1", "work/src", "work/src"), RECORDED);
        assert_eq!(fixture.turn("n1", "work/src", "work"), RECORDED);
        assert_eq!(fixture.turn("n1", "work/src", "unregistered"), RECORDED);

        assert_eq!(
            fixture.sessions(),
            [fixture.expected("n1", "work", "work/src")]
        );
    }

    #[test]
    fn ignores_sessions_outside_enabled_projects() {
        let fixture = Fixture::new();

        for start in ["unregistered", "work/private", "."] {
            assert_eq!(fixture.turn("n1", start, start), IGNORED, "{start}");
        }

        assert!(fixture.sessions().is_empty());
    }

    #[test]
    fn a_session_that_wanders_into_a_disabled_project_is_not_reported_from_there() {
        let fixture = Fixture::new();

        let link = fixture.root.join("work/link");
        symlink(fixture.root.join("work/private"), link).unwrap();

        for current in ["work/private", "work/link"] {
            assert_eq!(fixture.turn("n1", "work", current), IGNORED, "{current}");
        }

        assert!(fixture.sessions().is_empty());
    }

    #[test]
    fn a_session_relaunched_elsewhere_follows_only_somewhere_authorized() {
        let fixture = Fixture::new();
        fixture.turn("n1", "work", "work");

        assert_eq!(fixture.turn("n1", "unregistered", "unregistered"), IGNORED);
        assert_eq!(fixture.sessions(), [fixture.expected("n1", "work", "work")]);

        assert_eq!(fixture.turn("n1", "other", "other"), RECORDED);
        assert_eq!(
            fixture.sessions(),
            [fixture.expected("n1", "other", "other")]
        );
    }

    #[test]
    fn rejects_reports_that_cannot_be_trusted() {
        let fixture = Fixture::new();
        let bad = [
            ("", "work", "work"),
            ("a\nb", "work", "work"),
            ("n1", "missing", "work"),
            ("n1", "work", "gone"),
        ];

        for (native_id, start, current) in bad {
            let reply = fixture.turn(native_id, start, current);
            assert!(
                matches!(reply, Reply::Error(_)),
                "{native_id:?} {start} {current}"
            );
        }
        assert!(fixture.sessions().is_empty());
    }

    #[test]
    fn repeated_completions_queue_against_the_stored_session() {
        let fixture = Fixture::new();

        for text in ["first", "second"] {
            let report = completed(fixture.complete_ok("n1", "work/src", text));
            assert_eq!(report.notification, NotificationOutcome::Queued);
        }

        assert_eq!(
            fixture.column("SELECT state FROM outbox"),
            ["queued", "queued"]
        );
        let sessions = fixture.column("SELECT id FROM sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            fixture.column("SELECT session_id FROM outbox"),
            [sessions[0].clone(), sessions[0].clone()]
        );
    }

    #[test]
    fn a_reply_too_large_for_one_notification_is_replaced_by_a_stated_notice() {
        let fixture = Fixture::new();
        let big = "x".repeat(2 * 1024 * 1024);

        let report = completed(fixture.complete_ok("n1", "work", &big));

        assert_eq!(
            report.notification,
            NotificationOutcome::QueuedOmitted {
                bytes: big.len() as u64
            }
        );
        assert!(report.recorded);
        let content = fixture.column("SELECT content FROM outbox");
        assert_eq!(content.len(), 1);
        assert!(
            content[0].contains("Reply text omitted: 2097152 bytes"),
            "{}",
            content[0]
        );
    }

    #[test]
    fn a_reply_the_hook_left_out_is_queued_as_a_notice_and_the_session_recorded() {
        let fixture = Fixture::new();
        let settings = telegram_settings();
        let token = fixture.token_file();

        let report = completed(fixture.complete(
            "n1",
            "work",
            "work",
            ReplyText::Omitted {
                bytes: 9_000_000,
                reason: OmissionReason::TooLargeToTransmit,
            },
            Some(&settings),
            &token,
        ));

        assert_eq!(
            report.notification,
            NotificationOutcome::QueuedOmitted { bytes: 9_000_000 }
        );
        assert_eq!(fixture.column("SELECT count(*) FROM sessions"), ["1"]);
    }

    #[test]
    fn missing_credentials_record_the_session_and_queue_nothing() {
        let fixture = Fixture::new();
        let settings = telegram_settings();
        let absent = fixture.root.join("absent.token");

        let report = completed(fixture.complete(
            "n1",
            "work",
            "work",
            ReplyText::Text {
                text: "done".to_owned(),
            },
            Some(&settings),
            &absent,
        ));

        assert!(report.recorded);
        assert_eq!(
            report.notification,
            NotificationOutcome::Skipped(SkipReason::CredentialsUnavailable)
        );
        assert_eq!(fixture.column("SELECT count(*) FROM outbox"), ["0"]);
        assert_eq!(fixture.column("SELECT count(*) FROM sessions"), ["1"]);
    }

    #[test]
    fn unconfigured_messaging_records_quietly() {
        let fixture = Fixture::new();
        let token = fixture.root.join("absent.token");

        let report =
            completed(fixture.complete("n1", "work", "work", ReplyText::Absent, None, &token));

        assert!(report.recorded);
        assert_eq!(
            report.notification,
            NotificationOutcome::Skipped(SkipReason::NotConfigured)
        );
    }

    #[test]
    fn a_muted_project_records_the_session_but_queues_nothing() {
        let fixture = Fixture::new();
        fixture.mute("work", false);

        let report = completed(fixture.complete_ok("n1", "work", "quiet"));

        assert!(report.recorded);
        assert_eq!(
            report.notification,
            NotificationOutcome::Skipped(SkipReason::Muted)
        );
        assert_eq!(fixture.column("SELECT count(*) FROM outbox"), ["0"]);
        assert_eq!(fixture.column("SELECT count(*) FROM sessions"), ["1"]);
    }

    #[test]
    fn a_refused_notification_keeps_the_session_registered() {
        let fixture = Fixture::new();
        // Eight notifications just under 2 MiB fill the 16 MiB pending budget.
        let almost = "z".repeat(2 * 1024 * 1024 - 300);
        for n in 0..8 {
            let report = completed(fixture.complete_ok(&format!("filler{n}"), "work", &almost));
            assert_eq!(report.notification, NotificationOutcome::Queued);
        }
        let settings = telegram_settings();
        let token = fixture.token_file();

        let report = completed(fixture.complete(
            "refused",
            "work",
            "work",
            ReplyText::Text { text: almost },
            Some(&settings),
            &token,
        ));

        assert!(report.recorded);
        assert!(
            matches!(report.notification, NotificationOutcome::Refused(_)),
            "{report:?}"
        );
        assert_eq!(
            fixture.column("SELECT count(*) FROM sessions WHERE native_session_id = 'refused'"),
            ["1"]
        );
    }

    #[test]
    fn cancellation_follows_the_project_that_authorized_a_notification() {
        let fixture = Fixture::new();
        fixture.complete_ok("n1", "work/src", "queued in work");
        // The same session now reports from another project.
        fixture.complete_ok("n1", "other", "queued in other");
        assert_eq!(
            fixture.column("SELECT count(*) FROM outbox WHERE state = 'queued'"),
            ["2"]
        );

        // Disabling the session's current project cancels only what it authorized.
        fixture.disable("other");
        assert_eq!(
            fixture.column("SELECT project_id FROM outbox WHERE state = 'queued'"),
            [fixture.project_id("work")]
        );
        assert_eq!(
            fixture.column("SELECT count(*) FROM outbox WHERE state = 'discarded'"),
            ["1"]
        );

        fixture.disable("work");
        assert_eq!(
            fixture.column("SELECT count(*) FROM outbox WHERE state = 'discarded'"),
            ["2"]
        );
    }

    #[test]
    fn a_large_request_keeps_its_permit_until_its_job_ends_even_if_the_caller_gives_up() {
        let fixture = Fixture::new();
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let (release, gate) = std::sync::mpsc::channel::<()>();
        // Occupies the database thread, so the completion's job waits behind it.
        let blocker = fixture.database.run(move |_db| {
            let _ = gate.recv();
        });
        let completion = Completion {
            execution_nonce: None,
            turn: CompletedTurn {
                agent: "claude".to_owned(),
                session_id: "large".to_owned(),
                start_dir: fixture.root.join("work").into(),
                current_dir: fixture.root.join("work").into(),
            },
            background_tasks: 0,
            reply: ReplyText::Text {
                text: "x".repeat(1024),
            },
        };
        let messaging = Messaging {
            settings: None,
            token_file: Path::new("unused"),
        };

        fixture.runtime.block_on(async {
            let permit = std::sync::Arc::clone(&semaphore)
                .acquire_owned()
                .await
                .unwrap();
            let abandoned = async {
                // The caller gives up while its job is queued, as a connection timeout does.
                let outcome = tokio::time::timeout(
                    Duration::from_millis(200),
                    complete(
                        &fixture.database,
                        &Directories::default(),
                        messaging,
                        completion,
                        Some(permit),
                    ),
                )
                .await;
                assert!(outcome.is_err(), "the job waits behind the blocker");
                assert_eq!(
                    semaphore.available_permits(),
                    0,
                    "the queued job still holds the permit"
                );
                release.send(()).unwrap();
            };
            let (blocked, ()) = tokio::join!(blocker, abandoned);
            assert!(blocked.is_ok(), "the blocking job ran: {blocked:?}");

            for _ in 0..5000 {
                if semaphore.available_permits() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(
                semaphore.available_permits(),
                1,
                "the permit returns when the job ends"
            );
        });
    }
}
