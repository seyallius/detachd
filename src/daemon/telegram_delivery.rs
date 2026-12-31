//! Daemon-level tests of notification delivery. They run the real wiring of
//! `run_daemon`: the instance locks, the database worker, the outbox, the Telegram
//! provider and the sender, against a loopback mock of the Bot API. Notifications
//! are seeded through the persistence API. The token is a dummy, the endpoints are
//! loopback addresses on dynamically allocated ports, and nothing else is contacted.

use std::{
    collections::VecDeque,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde_json::Value;
use tokio::sync::oneshot;

use super::*;
use crate::{
    adapters::{
        persistence::{Database, NewNotification},
        telegram::{
            instance_id,
            mock::{Mock, Reply, TOKEN, healthy, reply},
            settings::TelegramSettings,
        },
    },
    domain::{
        AbsolutePath, AgentKind, ConversationId, NativeSession, NativeSessionId, NotificationId,
        Project, ProjectId, ProjectName, ProviderInstanceId, Session, SessionId,
    },
    messaging::Markdown,
};

/// The bot id the mock reports, which the dummy token carries.
const BOT: u64 = 123;
const CHAT: i64 = 42;
/// Each daemon start verifies the bot and chat once for delivery and once for the
/// inbound poller, so each verification request is seen this many times.
const VERIFICATIONS: usize = 2;
/// Bounds every wait. A transient failure waits one second before its retry.
const WAIT: Duration = Duration::from_secs(20);
const SERVER_ERROR: &str = r#"{"ok":false,"error_code":500,"description":"Internal Server Error"}"#;
const UNAUTHORIZED: &str = r#"{"ok":false,"error_code":401,"description":"Unauthorized"}"#;

/// Isolated directories and a dummy token for one daemon. Nothing is read from
/// the real home directory or the real configuration.
struct Env {
    _dir: tempfile::TempDir,
    paths: Paths,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = OsString::from(dir.path());
        let paths = Paths::resolve(|name| name.starts_with("XDG_").then(|| base.clone())).unwrap();
        paths.create_data_dir().unwrap();
        let token = paths.telegram_token_file();
        fs::create_dir_all(token.parent().unwrap()).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&token)
            .unwrap()
            .write_all(TOKEN.as_bytes())
            .unwrap();
        Self { _dir: dir, paths }
    }
}

/// The configuration for the mock at `base`. Plain text, so one request is one
/// message and the text is sent as written.
fn settings(base: &str) -> TelegramSettings {
    serde_json::from_value(
        serde_json::json!({ "api_url": base, "chat_id": CHAT, "format": "plain" }),
    )
    .unwrap()
}

/// The Bot API as the mock serves it, for the dummy token only. `scripted` answers
/// the first sends in order. `gate` holds the first send until the test releases
/// it. Accepted messages get ids 1, 2, ... Polls are held for their timeout, as
/// Telegram holds them, and then report nothing new.
fn bot(
    scripted: Vec<Reply>,
    gate: Option<mpsc::Receiver<()>>,
) -> impl Fn(&str, &str) -> Reply + Send + Sync + 'static {
    let scripted = Mutex::new(VecDeque::from(scripted));
    let gate = Mutex::new(gate);
    let ids = AtomicUsize::new(0);
    move |path, body| {
        if !path.starts_with(&format!("/bot{TOKEN}/")) {
            return reply(401, UNAUTHORIZED);
        }
        if path.ends_with("/getUpdates") {
            let timeout = serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|poll| poll["timeout"].as_u64())
                .unwrap_or(0);
            thread::sleep(Duration::from_secs(timeout));
            return reply(200, r#"{"ok":true,"result":[]}"#);
        }
        if !path.ends_with("/sendMessage") {
            return healthy(path);
        }
        let held = gate.lock().unwrap().take();
        if let Some(held) = held {
            let _ = held.recv();
        }
        let scripted_answer = scripted.lock().unwrap().pop_front();
        if let Some(answer) = scripted_answer {
            return answer;
        }
        let id = ids.fetch_add(1, Ordering::SeqCst) + 1;
        reply(
            200,
            &format!(r#"{{"ok":true,"result":{{"message_id":{id}}}}}"#),
        )
    }
}

/// Queues each text for `instance`, all in one real session of one project. The
/// notifications are bound to that session, as the hook path would bind them.
fn seed(paths: &Paths, instance: &ProviderInstanceId, texts: &[&str]) -> Vec<NotificationId> {
    let mut db = Database::open(&paths.database_file()).unwrap();
    let project = Project {
        id: ProjectId::random(),
        name: ProjectName::new("app").unwrap(),
        path: AbsolutePath::new("/w/app").unwrap(),
        enabled: true,
    };
    db.add_project(&project).unwrap();
    let session = Session {
        id: SessionId::random(),
        project_id: project.id,
        native: NativeSession {
            agent: AgentKind::Claude,
            id: NativeSessionId::new("n1").unwrap(),
        },
        working_dir: AbsolutePath::new("/w/app").unwrap(),
    };
    db.record_session(&session).unwrap();
    let conversation = ConversationId::new(CHAT.to_string()).unwrap();
    texts
        .iter()
        .map(|text| {
            let content = Markdown::new(*text).unwrap();
            db.enqueue(
                &NewNotification {
                    session: &session.id,
                    instance,
                    conversation: &conversation,
                    content: &content,
                },
                0,
            )
            .unwrap()
        })
        .collect()
}

/// Reads one value with a fresh connection, as an operator's tool would.
fn query<T: rusqlite::types::FromSql>(paths: &Paths, sql: &str) -> T {
    let db = Database::open(&paths.database_file()).unwrap();
    db.connection()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn state(paths: &Paths, id: &NotificationId) -> String {
    query(
        paths,
        &format!("SELECT state FROM outbox WHERE id = '{id}'"),
    )
}

/// The text of each send the mock received, in order.
fn sent_texts(mock: &Mock) -> Vec<String> {
    mock.requests()
        .iter()
        .filter(|(path, _)| path.ends_with("/sendMessage"))
        .map(|(_, body)| {
            let sent: Value = serde_json::from_str(body).unwrap();
            sent["text"].as_str().unwrap().to_owned()
        })
        .collect()
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// The daemon on its own thread, running as `run_as` does.
struct Running {
    stop: oneshot::Sender<()>,
    thread: JoinHandle<Result<(), DaemonError>>,
}

/// Starts the daemon. `release` is sent when shutdown begins, which lets a send
/// that the test holds finish during the grace period.
fn start(
    paths: &Paths,
    telegram: Option<TelegramSettings>,
    release: Option<mpsc::Sender<()>>,
) -> Running {
    let paths = paths.clone();
    let (stop, stopped) = oneshot::channel::<()>();
    let thread = thread::spawn(move || -> Result<(), DaemonError> {
        let shutdown = async move {
            let _ = stopped.await;
            // The daemon stops delivery synchronously once this completes, on the
            // same single-threaded runtime. A send released here therefore cannot
            // be followed by a claim.
            if let Some(release) = release {
                let _ = release.send(());
            }
        };
        block_on_then_abandon(run_daemon(&paths, telegram.as_ref(), shutdown))?
    });
    Running { stop, thread }
}

impl Running {
    /// Asks the daemon to stop, then waits, bounded, for it to exit.
    fn shutdown(self) -> Result<(), DaemonError> {
        let _ = self.stop.send(());
        let started = Instant::now();
        while !self.thread.is_finished() {
            assert!(started.elapsed() < WAIT, "the daemon did not stop in time");
            thread::sleep(Duration::from_millis(10));
        }
        self.thread.join().unwrap()
    }
}

#[test]
fn starts_with_a_valid_configuration_and_a_dummy_token_then_stops_cleanly() {
    let env = Env::new();
    let mock = Mock::start(bot(vec![], None));

    let daemon = start(&env.paths, Some(settings(&mock.base)), None);
    wait_until("the bot and chat to be verified", || {
        mock.count("/getChat") == VERIFICATIONS
    });
    daemon.shutdown().unwrap();

    assert_eq!(mock.count("/getMe"), VERIFICATIONS);
    assert_eq!(
        mock.count("/sendMessage"),
        0,
        "an empty queue sends nothing"
    );
    assert!(
        !env.paths.socket_file().unwrap().exists(),
        "the socket is removed on exit"
    );
}

#[test]
fn a_session_bound_notification_is_delivered_and_its_outcome_recorded_together() {
    let env = Env::new();
    let mock = Mock::start(bot(vec![], None));
    let settings = settings(&mock.base);
    let instance = instance_id(&settings.api_url, BOT).unwrap();
    let ids = seed(&env.paths, &instance, &["Build finished"]);

    let daemon = start(&env.paths, Some(settings), None);
    wait_until("the notification to be delivered", || {
        state(&env.paths, &ids[0]) == "delivered"
    });
    daemon.shutdown().unwrap();

    let sent = mock.last_body("/sendMessage");
    assert_eq!(sent["chat_id"], CHAT);
    assert_eq!(sent["text"], "Build finished");
    // The mapping of the accepted message and its delivered part were written in
    // the same transaction as the outcome, and point at the notification's session.
    let consistent: i64 = query(
        &env.paths,
        "SELECT count(*) FROM outbox o \
         JOIN delivered_parts d ON d.outbox_sequence = o.sequence \
         JOIN message_mappings m ON m.provider_instance = d.provider_instance \
             AND m.conversation_id = d.conversation_id AND m.message_id = d.message_id \
         WHERE o.state = 'delivered' AND o.content IS NULL \
             AND m.message_id = '1' AND m.session_id = o.session_id",
    );
    assert_eq!(consistent, 1);
    let mappings: i64 = query(&env.paths, "SELECT count(*) FROM message_mappings");
    assert_eq!(mappings, 1);
}

#[test]
fn a_held_poll_does_not_delay_a_notification() {
    let env = Env::new();
    // The poller's first request is held for its full timeout, as Telegram holds it.
    let mock = Mock::start(bot(vec![], None));
    let settings = settings(&mock.base);
    let instance = instance_id(&settings.api_url, BOT).unwrap();
    let ids = seed(&env.paths, &instance, &["sent during a poll"]);

    let daemon = start(&env.paths, Some(settings), None);
    wait_until("the notification to be delivered", || {
        state(&env.paths, &ids[0]) == "delivered"
    });
    daemon.shutdown().unwrap();

    assert_eq!(sent_texts(&mock), ["sent during a poll"]);
    assert_eq!(mock.count("/getUpdates"), 1, "the poll was in flight");
}

#[test]
fn a_transient_send_failure_is_retried_until_the_message_is_delivered() {
    let env = Env::new();
    let mock = Mock::start(bot(vec![reply(500, SERVER_ERROR)], None));
    let settings = settings(&mock.base);
    let instance = instance_id(&settings.api_url, BOT).unwrap();
    let ids = seed(&env.paths, &instance, &["Retry me"]);

    let daemon = start(&env.paths, Some(settings), None);
    wait_until("the notification to be delivered", || {
        state(&env.paths, &ids[0]) == "delivered"
    });
    daemon.shutdown().unwrap();

    assert_eq!(
        mock.count("/sendMessage"),
        2,
        "one failed send, then one delivery"
    );
    assert_eq!(sent_texts(&mock), ["Retry me", "Retry me"]);
    let ambiguous: i64 = query(&env.paths, "SELECT ambiguous_count FROM outbox");
    assert_eq!(ambiguous, 0, "a server error is not an ambiguous outcome");
    let mappings: i64 = query(&env.paths, "SELECT count(*) FROM message_mappings");
    assert_eq!(mappings, 1, "only the accepted attempt is mapped");
}

#[test]
fn a_restart_delivers_what_was_pending_and_never_resends_what_was_sent() {
    let env = Env::new();
    let (release, gate) = mpsc::channel::<()>();
    let mock = Mock::start(bot(vec![], Some(gate)));
    let settings = settings(&mock.base);
    let instance = instance_id(&settings.api_url, BOT).unwrap();
    let ids = seed(&env.paths, &instance, &["first", "second"]);

    // The first send is in flight when shutdown begins. It finishes within the
    // grace period, and the second notification stays queued.
    let first_run = start(&env.paths, Some(settings.clone()), Some(release));
    wait_until("the first send to be in flight", || {
        mock.count("/sendMessage") == 1
    });
    first_run.shutdown().unwrap();
    assert_eq!(state(&env.paths, &ids[0]), "delivered");
    assert_eq!(state(&env.paths, &ids[1]), "queued");

    let second_run = start(&env.paths, Some(settings), None);
    wait_until("the second notification to be delivered", || {
        state(&env.paths, &ids[1]) == "delivered"
    });
    second_run.shutdown().unwrap();

    assert_eq!(
        sent_texts(&mock),
        ["first", "second"],
        "each is sent exactly once"
    );
    let mappings: i64 = query(&env.paths, "SELECT count(*) FROM message_mappings");
    assert_eq!(mappings, 2);
}

#[test]
fn a_changed_destination_holds_its_notifications_and_reverting_resumes_them() {
    let env = Env::new();
    let old = Mock::start(bot(vec![], None));
    let new = Mock::start(bot(vec![], None));
    let old_settings = settings(&old.base);
    let instance = instance_id(&old_settings.api_url, BOT).unwrap();
    let ids = seed(&env.paths, &instance, &["sent before the change"]);

    // The configuration now names another endpoint, which is another instance. The
    // queued notification belongs to the old one, so it is not claimed.
    let changed = start(&env.paths, Some(settings(&new.base)), None);
    wait_until("the changed endpoint to be verified", || {
        new.count("/getChat") == VERIFICATIONS
    });
    changed.shutdown().unwrap();

    assert_eq!(state(&env.paths, &ids[0]), "queued");
    let bound: String = query(
        &env.paths,
        &format!(
            "SELECT provider_instance FROM outbox WHERE id = '{}'",
            ids[0]
        ),
    );
    assert_eq!(bound, instance.as_str(), "the destination is never rebound");
    assert_eq!(new.count("/sendMessage"), 0);
    assert_eq!(old.count("/sendMessage"), 0);

    let reverted = start(&env.paths, Some(old_settings), None);
    wait_until("the held notification to be delivered", || {
        state(&env.paths, &ids[0]) == "delivered"
    });
    reverted.shutdown().unwrap();

    assert_eq!(sent_texts(&old), ["sent before the change"]);
    assert_eq!(new.count("/sendMessage"), 0);
}

/// Starts the daemon with `settings` and waits until its socket accepts requests.
fn serve(paths: &Paths, settings: TelegramSettings) -> Running {
    let daemon = start(paths, Some(settings), None);
    // A probe, not the file: the file appears a moment before the daemon accepts.
    wait_until("the daemon to answer", || {
        ipc::call(
            &paths.socket_file().unwrap(),
            ipc::Command::Status,
            Duration::from_secs(1),
        )
        .is_ok()
    });
    daemon
}

/// Registers `dir` as a project through the running daemon, as the CLI does.
fn add_project(paths: &Paths, dir: &Path) {
    let reply = ask(
        paths,
        ipc::Command::Project(ipc::ProjectRequest::Add {
            path: dir.to_path_buf().into(),
            name: None,
        }),
    );
    assert!(matches!(reply, ipc::Reply::Projects(_)), "{reply:?}");
}

/// One request to the running daemon, as the CLI and the hook make them.
fn ask(paths: &Paths, command: ipc::Command) -> ipc::Reply {
    ipc::call(&paths.socket_file().unwrap(), command, WAIT).unwrap()
}

/// A completed turn in `dir` whose reply is `text`, as the hook reports it.
fn completion(dir: &Path, text: &str) -> ipc::Command {
    ipc::Command::Completion(ipc::Completion {
        execution_nonce: None,
        turn: ipc::CompletedTurn {
            agent: "claude".to_owned(),
            session_id: "agent-session".to_owned(),
            start_dir: dir.as_os_str().to_owned(),
            current_dir: dir.as_os_str().to_owned(),
        },
        background_tasks: 0,
        reply: ipc::ReplyText::Text {
            text: text.to_owned(),
        },
    })
}

fn outcome_of(reply: ipc::Reply) -> ipc::CompletionReport {
    match reply {
        ipc::Reply::Completed(report) => report,
        other => panic!("expected a completion report, got {other:?}"),
    }
}

/// The delivery part of the running daemon's status.
fn delivery(paths: &Paths) -> Option<ipc::DeliveryStatus> {
    match ask(paths, ipc::Command::Status) {
        ipc::Reply::Status(status) => status.delivery,
        other => panic!("expected a status reply, got {other:?}"),
    }
}

/// How many notifications are in `state`.
fn count_in(paths: &Paths, state: &str) -> i64 {
    query(
        paths,
        &format!("SELECT count(*) FROM outbox WHERE state = '{state}'"),
    )
}

impl Env {
    /// A project directory under this test's own temporary directory.
    fn project_dir(&self, name: &str) -> PathBuf {
        let dir = self._dir.path().canonicalize().unwrap().join(name);
        fs::create_dir(&dir).unwrap();
        dir
    }
}

#[test]
fn a_completion_is_delivered_with_its_header_and_reply_while_the_sender_is_ready() {
    let env = Env::new();
    let mock = Mock::start(bot(vec![], None));
    let work = env.project_dir("app");
    let daemon = serve(&env.paths, settings(&mock.base));
    add_project(&env.paths, &work);

    let report = outcome_of(ask(&env.paths, completion(&work, "All tests pass.")));
    assert!(report.recorded);
    assert!(
        matches!(report.notification, ipc::NotificationOutcome::Queued),
        "{:?}",
        report.notification
    );
    wait_until("the completion to be delivered", || {
        count_in(&env.paths, "delivered") == 1
    });
    let status = delivery(&env.paths).expect("a running sender reports its state");
    daemon.shutdown().unwrap();

    assert_eq!(status.state, ipc::DeliveryState::Ready);
    assert_eq!(
        status.queue.map(|queue| queue.pending),
        Some(0),
        "nothing is left waiting"
    );
    // The plain format drops emphasis markers but keeps inline-code backticks.
    let texts = sent_texts(&mock);
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].starts_with("Claude Code · project `app` · session `"),
        "{}",
        texts[0]
    );
    assert!(texts[0].ends_with("All tests pass."), "{}", texts[0]);
}

#[test]
fn muting_discards_what_waits_and_nothing_further_is_sent() {
    let env = Env::new();
    let (release, held) = mpsc::channel();
    // The first send is held at the bot until the test releases it.
    let mock = Mock::start(bot(vec![], Some(held)));
    let work = env.project_dir("app");
    let daemon = serve(&env.paths, settings(&mock.base));
    add_project(&env.paths, &work);

    let first = outcome_of(ask(&env.paths, completion(&work, "first")));
    assert!(matches!(
        first.notification,
        ipc::NotificationOutcome::Queued
    ));
    wait_until("the first message to be in flight", || {
        count_in(&env.paths, "sending") == 1
    });
    let second = outcome_of(ask(&env.paths, completion(&work, "second")));
    assert!(matches!(
        second.notification,
        ipc::NotificationOutcome::Queued
    ));

    let muted = ask(
        &env.paths,
        ipc::Command::SetNotifications { enabled: false },
    );
    assert!(
        matches!(muted, ipc::Reply::Notifications { enabled: false }),
        "{muted:?}"
    );
    // The message in flight may finish; the one still waiting must not be sent.
    release.send(()).unwrap();
    // Muting marks the in-flight row discarded at once, so its outcome is
    // recorded as a delivered part rather than as a delivered row.
    wait_until("the in-flight message to be recorded", || {
        query::<i64>(&env.paths, "SELECT count(*) FROM delivered_parts") == 1
    });
    daemon.shutdown().unwrap();

    let texts = sent_texts(&mock);
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].ends_with("first"), "{texts:?}");
    assert_eq!(
        count_in(&env.paths, "discarded"),
        2,
        "both rows are discarded"
    );
}

#[test]
fn missing_credentials_keep_the_session_and_status_names_the_token() {
    let env = Env::new();
    fs::remove_file(env.paths.telegram_token_file()).unwrap();
    let mock = Mock::start(bot(vec![], None));
    let work = env.project_dir("app");
    let daemon = serve(&env.paths, settings(&mock.base));
    add_project(&env.paths, &work);

    let report = outcome_of(ask(&env.paths, completion(&work, "Done.")));
    assert!(report.recorded, "the session is recorded without a token");
    assert!(
        matches!(
            report.notification,
            ipc::NotificationOutcome::Skipped(ipc::SkipReason::CredentialsUnavailable)
        ),
        "{:?}",
        report.notification
    );
    wait_until("status to report the missing token", || {
        matches!(
            delivery(&env.paths),
            Some(ipc::DeliveryStatus {
                state: ipc::DeliveryState::CredentialsUnavailable,
                ..
            })
        )
    });
    daemon.shutdown().unwrap();

    assert_eq!(
        mock.count("/getMe"),
        0,
        "nothing is contacted without a token"
    );
    assert_eq!(query::<i64>(&env.paths, "SELECT count(*) FROM outbox"), 0);
    assert_eq!(query::<i64>(&env.paths, "SELECT count(*) FROM sessions"), 1);
}
