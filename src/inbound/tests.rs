//! Deterministic tests of the poller. The provider is a fake that serves scripted
//! replies and records every request and every direct send. The database is real,
//! in a temporary directory.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use super::*;
use crate::domain::{MessageId, ProviderInstanceId};
use crate::{
    adapters::persistence::{Database, Worker},
    domain::{
        AbsolutePath, AgentKind, NativeSession, NativeSessionId, Project, ProjectId, ProjectName,
        Session, SessionId,
    },
    messaging::{Content, Cursor, DeliveryError, Inbound, Received, Sent, Step},
};

const CONVERSATION: &str = "42";
const WAIT: Duration = Duration::from_secs(10);
const TIMING: Timing = Timing {
    pace: Duration::ZERO,
    initial_backoff: Duration::from_millis(5),
    max_backoff: Duration::from_millis(20),
    idle: Duration::from_millis(5),
    commit_tries: 5,
};

/// The state the fake shares with the test, so the test can script and observe it
/// while the poller owns a clone of the fake.
#[derive(Default)]
struct Shared {
    script: Mutex<VecDeque<Result<Vec<Update>, DeliveryError>>>,
    requests: Mutex<Vec<(i64, Duration)>>,
    sent: Mutex<Vec<String>>,
    connects: AtomicUsize,
}

#[derive(Clone)]
struct Fake {
    shared: Arc<Shared>,
    instance: ProviderInstanceId,
}

impl Fake {
    fn new() -> Self {
        Self {
            shared: Arc::new(Shared::default()),
            instance: ProviderInstanceId::new("telegram:test#1").unwrap(),
        }
    }

    fn script(&self, outcomes: Vec<Result<Vec<Update>, DeliveryError>>) {
        self.shared.script.lock().unwrap().extend(outcomes);
    }

    fn requests(&self) -> Vec<(i64, Duration)> {
        self.shared.requests.lock().unwrap().clone()
    }

    fn sent(&self) -> Vec<String> {
        self.shared.sent.lock().unwrap().clone()
    }

    fn connects(&self) -> usize {
        self.shared.connects.load(Ordering::SeqCst)
    }
}

impl MessagingProvider for Fake {
    type Plan = String;

    fn instance(&self) -> &ProviderInstanceId {
        &self.instance
    }

    fn plan(&self, content: &Markdown) -> Result<String, DeliveryError> {
        Ok(content.as_str().to_owned())
    }

    fn start(&self, _plan: &String) -> Cursor {
        Cursor::from_stored("start".to_owned())
    }

    fn is_complete(&self, _plan: &String, cursor: &Cursor) -> bool {
        cursor.as_stored() == "done"
    }

    async fn send_next(
        &self,
        _conversation: &ConversationId,
        plan: &String,
        _cursor: &Cursor,
    ) -> Step {
        self.shared.sent.lock().unwrap().push(plan.clone());
        Step {
            cursor: Cursor::from_stored("done".to_owned()),
            outcome: Ok(Sent {
                units: 0..1,
                message_id: MessageId::new("1").unwrap(),
            }),
        }
    }
}

impl Updates for Fake {
    async fn fetch(
        &self,
        offset: i64,
        wait: Duration,
        _limit: u8,
    ) -> Result<Vec<Update>, DeliveryError> {
        self.shared.requests.lock().unwrap().push((offset, wait));
        let next = self.shared.script.lock().unwrap().pop_front();
        match next {
            Some(outcome) => outcome,
            // An empty script answers as a long poll with nothing new would.
            None => {
                tokio::time::sleep(Duration::from_millis(2)).await;
                Ok(Vec::new())
            }
        }
    }
}

/// A connect function that counts its calls and always succeeds.
fn connecting(
    fake: &Fake,
) -> impl FnMut() -> std::future::Ready<Result<(Fake, ConversationId), ConnectFailure>> + Send + 'static
{
    let fake = fake.clone();
    move || {
        fake.shared.connects.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok((
            fake.clone(),
            ConversationId::new(CONVERSATION).unwrap(),
        )))
    }
}

fn start(fake: &Fake, worker: &Arc<Worker>) -> Poller {
    Poller::spawn(connecting(fake), Arc::clone(worker), TIMING)
}

/// A database with one enabled project and one session, whose message `100` is in
/// the owner's chat, so a reply to it routes to that session.
fn database() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    Arc<Worker>,
    SessionId,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("detachd.db");
    let mut db = Database::open(&path).unwrap();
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
    db.connection()
        .execute(
            "INSERT INTO message_mappings (provider_instance, conversation_id, message_id, session_id) \
             VALUES ('telegram:test#1', '42', '100', ?1)",
            [session.id.to_string()],
        )
        .unwrap();
    let worker = Arc::new(Worker::spawn(db).unwrap());
    (dir, path, worker, session.id)
}

/// A text message from the owner, optionally replying to `reply_to`.
fn text(update: i64, message: &str, reply_to: Option<&str>, body: &str) -> Update {
    Update {
        id: update,
        received: Received::Message(Inbound {
            conversation: ConversationId::new(CONVERSATION).unwrap(),
            message: MessageId::new(message).unwrap(),
            reply_to: reply_to.map(|id| MessageId::new(id).unwrap()),
            content: Content::Text(body.to_owned()),
        }),
    }
}

/// Counts rows with a fresh connection, as an operator's tool would.
fn count(path: &Path, sql: &str) -> i64 {
    let db = Database::open(path).unwrap();
    db.connection()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

/// Waits until `ready` holds, bounded. Polls on the test runtime, so the poller runs.
async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn a_fresh_poll_starts_at_offset_zero_and_confirms_only_after_recording() {
    let (_dir, path, worker, _) = database();
    let fake = Fake::new();
    fake.script(vec![Ok(vec![text(5, "201", None, "/help")])]);
    let poller = start(&fake, &worker);

    until("the confirmation", || {
        fake.requests().iter().any(|(offset, _)| *offset == 6)
    })
    .await;

    let requests = fake.requests();
    assert_eq!(requests[0], (0, LONG_POLL));
    assert!(requests.contains(&(6, CONFIRM)));
    assert_eq!(count(&path, "SELECT count(*) FROM inbound_updates"), 1);
    assert_eq!(fake.sent(), vec![crate::domain::Reply::Help.text()]);
    poller.finish(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_confirmation_that_returns_newer_updates_processes_them_before_a_fresh_poll() {
    let (_dir, path, worker, _) = database();
    let fake = Fake::new();
    fake.script(vec![
        Ok(vec![text(5, "201", None, "/help")]),
        Ok(vec![text(6, "202", None, "/projects")]),
    ]);
    let poller = start(&fake, &worker);

    until("both batches to be recorded", || {
        count(&path, "SELECT count(*) FROM inbound_updates") == 2
    })
    .await;
    // Wait for the request after the second confirmation, not just the confirmation:
    // the poll that follows it is only sent once the confirmation has returned.
    until("a fresh poll after the second confirmation", || {
        let requests = fake.requests();
        requests
            .iter()
            .position(|r| *r == (7, CONFIRM))
            .is_some_and(|at| requests.len() > at + 1)
    })
    .await;

    let requests = fake.requests();
    let position = requests.iter().position(|r| *r == (7, CONFIRM)).unwrap();
    assert_eq!(requests[0], (0, LONG_POLL));
    assert_eq!(requests[1], (6, CONFIRM));
    assert_eq!(requests[position + 1].0, 0, "a fresh poll follows");
    poller.finish(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_database_failure_before_recording_leaves_the_batch_unconfirmed() {
    let (_dir, path, worker, _) = database();
    // Break the audit table, so recording the batch fails and rolls back.
    Database::open(&path)
        .unwrap()
        .connection()
        .execute_batch("DROP TABLE inbound_updates")
        .unwrap();
    let fake = Fake::new();
    let batch = vec![text(5, "201", None, "/help")];
    fake.script(vec![Ok(batch.clone()), Ok(batch)]);
    let poller = start(&fake, &worker);

    until("a redelivery of the batch", || {
        fake.requests()
            .iter()
            .filter(|(offset, _)| *offset == 0)
            .count()
            >= 2
    })
    .await;

    assert!(
        fake.requests().iter().all(|(offset, _)| *offset != 6),
        "an unrecorded batch must never be confirmed: {:?}",
        fake.requests()
    );
    assert!(
        fake.sent().is_empty(),
        "nothing is answered for an unrecorded batch"
    );
    poller.finish(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_transient_failure_is_retried_from_offset_zero_without_confirming() {
    let (_dir, path, worker, _) = database();
    let fake = Fake::new();
    fake.script(vec![
        Err(DeliveryError::Transient {
            reason: "could not connect to the API address".to_owned(),
        }),
        Ok(vec![text(5, "201", None, "/help")]),
    ]);
    let poller = start(&fake, &worker);

    until("the confirmation", || {
        fake.requests().contains(&(6, CONFIRM))
    })
    .await;

    let requests = fake.requests();
    assert_eq!(requests[0].0, 0);
    assert_eq!(requests[1].0, 0, "the retry asks from offset zero again");
    assert_eq!(count(&path, "SELECT count(*) FROM inbound_updates"), 1);
    poller.finish(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_refused_connection_is_made_again_with_backoff_not_in_a_tight_loop() {
    let (_dir, _path, worker, _) = database();
    let fake = Fake::new();
    fake.script(vec![Err(DeliveryError::Paused {
        reason: "Telegram refused the request".to_owned(),
    })]);
    let poller = start(&fake, &worker);

    until("a second connection", || fake.connects() >= 2).await;

    assert!(
        fake.connects() < 50,
        "reconnections must back off, not spin: {}",
        fake.connects()
    );
    poller.finish(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn unauthorized_and_edited_updates_are_recorded_and_never_answered() {
    let (_dir, path, worker, _) = database();
    let fake = Fake::new();
    fake.script(vec![Ok(vec![
        Update {
            id: 5,
            received: Received::Unauthorized,
        },
        Update {
            id: 6,
            received: Received::Ignored("not a new message"),
        },
    ])]);
    let poller = start(&fake, &worker);

    until("both updates to be recorded", || {
        count(&path, "SELECT count(*) FROM inbound_updates") == 2
    })
    .await;

    assert!(fake.sent().is_empty());
    assert_eq!(count(&path, "SELECT count(*) FROM executions"), 0);
    assert_eq!(count(&path, "SELECT count(*) FROM outbox"), 0);
    poller.finish(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_prompt_is_queued_in_its_session_and_acknowledged_through_the_outbox() {
    let (_dir, path, worker, _) = database();
    let fake = Fake::new();
    fake.script(vec![Ok(vec![text(5, "201", Some("100"), "do it")])]);
    let poller = start(&fake, &worker);

    until("the prompt to be queued", || {
        count(&path, "SELECT count(*) FROM executions") == 1
    })
    .await;

    assert_eq!(
        count(
            &path,
            "SELECT count(*) FROM outbox WHERE kind = 'solicited'"
        ),
        1
    );
    assert!(
        fake.sent().is_empty(),
        "the acknowledgement goes through the outbox, not directly"
    );
    poller.finish(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_stop_request_ends_a_waiting_poller_promptly() {
    let (_dir, _path, worker, _) = database();
    let fake = Fake::new();
    let poller = start(&fake, &worker);
    until("the first request", || !fake.requests().is_empty()).await;

    let started = Instant::now();
    poller.finish(Duration::from_secs(5)).await;

    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_provider_stated_wait_is_not_shortened_by_the_backoff_cap() {
    let stated = DeliveryError::RateLimited {
        retry_after: Some(Duration::from_secs(600)),
    };

    assert_eq!(
        retry_delay(&stated, 1, TIMING),
        Duration::from_secs(600),
        "the provider's wait is obeyed in full, as outbound delivery does"
    );
}

#[test]
fn an_unstated_wait_or_failure_backs_off_within_the_cap() {
    let unstated = DeliveryError::RateLimited { retry_after: None };
    let transient = DeliveryError::Transient {
        reason: "timeout".to_owned(),
    };

    assert_eq!(retry_delay(&transient, 1, TIMING), TIMING.initial_backoff);
    assert_eq!(retry_delay(&transient, 50, TIMING), TIMING.max_backoff);
    assert_eq!(retry_delay(&unstated, 50, TIMING), TIMING.max_backoff);
}
