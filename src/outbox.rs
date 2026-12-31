//! Delivers queued notifications to one provider destination, in order.
//!
//! One sender task runs per daemon. It connects to the destination, retrying with
//! backoff until it can, then claims the oldest due notification on the database
//! thread, sends one part with no database access, and records the outcome on the
//! database thread. A part is recorded before the next one is sent. If recording
//! fails, the same outcome is recorded again; the message is never sent again for
//! that reason.

use std::{
    future::Future,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{sync::watch, task::JoinHandle};

use crate::{
    adapters::persistence::{Claim, Part, Settled, Settlement, Stats, Work, Worker},
    domain::{ConversationId, NotificationId},
    messaging::{Cursor, DeliveryError, Destination, MessagingProvider, Step},
};

/// The longest single sleep. The sender re-checks the time and any stop request
/// after each one, so a suspended machine or a clock change cannot strand it.
const MAX_SLEEP: Duration = Duration::from_secs(60);

/// Pacing and retry policy. Production uses [`Timing::DEFAULT`]; tests shorten it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timing {
    /// The gap between two accepted messages to the same destination.
    pub pace: Duration,
    /// The delay after the first failure. It doubles with each consecutive
    /// failure, up to `max_backoff`. A provider's `retry_after` may exceed it.
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// How often an empty queue is checked. shortcut: polls the database once a
    /// second; wake the sender on enqueue when hook integration adds a producer.
    pub idle: Duration,
    /// Tries to record one outcome before delivery stops visibly.
    pub commit_tries: u32,
}

impl Timing {
    pub(crate) const DEFAULT: Self = Self {
        pace: Duration::from_secs(1),
        initial_backoff: Duration::from_secs(1),
        max_backoff: Duration::from_secs(300),
        idle: Duration::from_secs(1),
        commit_tries: 5,
    };
}

/// Why the sender stopped by itself. Nothing is sent after this, so the queue
/// holds the notification as it was, and it is recovered on the next start.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SenderError {
    #[error(
        "the outcome of a sent message could not be saved after {tries} tries ({reason}); \
         that message may be sent again after a restart"
    )]
    Persistence { tries: u32, reason: String },
}

/// What the sender is doing, as status reports it. Only the sender task
/// publishes this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SenderState {
    /// Verifying the bot and chat; `attempts` have failed so far. `reason` is the
    /// status text of the last failed attempt, if there was one.
    Connecting {
        attempts: u32,
        reason: Option<String>,
    },
    /// The token cannot be read or holds no valid token. Retried, since the file
    /// is read again on every attempt.
    CredentialsUnavailable,
    /// Connected, and no send has failed since the last accepted message.
    Ready,
    /// Connected, but sends keep failing: `failures` in a row, retried after a
    /// delay. Kept after a reconnect, so a successful connection cannot hide it.
    Backoff { failures: u32 },
    /// The bot refused a send, so the connection is rebuilt. Kept from the refusal
    /// until a message is accepted, across the reconnect.
    Paused,
    /// Stopped by itself, for a fixed reason. Nothing is sent until a restart.
    Failed { reason: &'static str },
}

/// The sender's state, and the destination it delivers to while connected. The
/// destination is absent unless connected, so counts never claim that waiting
/// notifications are being sent when they are not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Published {
    pub(crate) state: SenderState,
    pub(crate) destination: Option<Destination>,
}

/// Why a connection attempt failed. Both kinds are retried. The kind decides
/// what status says. Texts must not contain secrets.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ConnectFailure {
    /// The token file cannot be read or holds no valid token.
    #[error("{0}")]
    Credentials(String),
    /// The bot or the chat could not be verified. `detail` goes to the daemon log;
    /// `status` is the fixed text that status shows.
    #[error("{detail}")]
    Unverified { detail: String, status: String },
}

const UNSAVED: &str = "an outcome could not be saved; see the daemon log";
const STOPPED: &str = "the delivery task ended unexpectedly; see the daemon log";

/// Read access to the sender's published state, for status.
#[derive(Clone)]
pub(crate) struct Observer(watch::Receiver<Published>);

impl Observer {
    /// The current state. A task that ended without a stop request has dropped its
    /// sender; that reads as failed, unless it already recorded why.
    pub(crate) fn published(&self) -> Published {
        // Read the closed flag first. A failure published before the sender drops is
        // then returned as it was recorded, not replaced by the generic reason.
        let closed = self.0.has_changed().is_err();
        let last = self.0.borrow().clone();
        if closed && !matches!(last.state, SenderState::Failed { .. }) {
            return Published {
                state: SenderState::Failed { reason: STOPPED },
                destination: None,
            };
        }
        last
    }
}

/// The running sender for one destination, and the means to stop it.
pub(crate) struct Delivery {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
    observed: Observer,
}

impl Delivery {
    /// Starts sending the queue. `connect` is called until it returns a provider
    /// and the conversation to send to; it is called again after a provider reports
    /// that it is paused. Each call should re-read whatever it needs, such as the
    /// token file. Its error text is logged, so it must not contain secrets. Status
    /// shows only the kind of failure.
    pub(crate) fn spawn<P, F, Fut>(connect: F, worker: Arc<Worker>, timing: Timing) -> Self
    where
        P: MessagingProvider + 'static,
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(P, ConversationId), ConnectFailure>> + Send + 'static,
    {
        let (stop, stopping) = watch::channel(false);
        let (state, observed) = watch::channel(Published {
            state: SenderState::Connecting {
                attempts: 0,
                reason: None,
            },
            destination: None,
        });
        let task = tokio::spawn(async move {
            if let Err(error) = run::<P, F, Fut>(connect, worker, stopping, timing, &state).await {
                tracing::error!(%error, "notification delivery stopped");
                let _ = state.send_replace(Published {
                    state: SenderState::Failed { reason: UNSAVED },
                    destination: None,
                });
            }
        });
        Self {
            stop,
            task,
            observed: Observer(observed),
        }
    }

    /// Read access to the state this sender publishes. Still readable after the
    /// sender has stopped.
    pub(crate) fn observer(&self) -> Observer {
        self.observed.clone()
    }

    /// Stops claiming new notifications. A part already being sent is allowed to
    /// finish and be recorded, and a connection attempt in progress is abandoned.
    pub(crate) fn request_stop(&self) {
        let _ = self.stop.send_replace(true);
    }

    /// Stops, then waits up to `grace` for the sender to finish. Past the grace
    /// period the task is aborted. A part abandoned that way is recovered as
    /// possibly ambiguous on the next start.
    pub(crate) async fn finish(mut self, grace: Duration) {
        self.request_stop();
        if tokio::time::timeout(grace, &mut self.task).await.is_err() {
            tracing::warn!(
                ?grace,
                "abandoning a notification delivery that did not finish in time"
            );
            self.task.abort();
            let _ = (&mut self.task).await;
        }
    }
}

/// What the sender does next, beyond recording an outcome.
#[derive(Debug, Default)]
struct Flow {
    /// Nothing is claimed before this time, for the whole destination.
    not_before: Option<i64>,
    /// The provider reported that it is paused, so the connection is rebuilt.
    reconnect: bool,
}

/// Failure counts that drive backoff. Only an accepted message resets them; a
/// successful connection does not.
#[derive(Debug, Default)]
struct Counters {
    failures: u32,
    throttles: u32,
}

async fn run<P, F, Fut>(
    mut connect: F,
    worker: Arc<Worker>,
    mut stopping: watch::Receiver<bool>,
    timing: Timing,
    state: &watch::Sender<Published>,
) -> Result<(), SenderError>
where
    P: MessagingProvider,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(P, ConversationId), ConnectFailure>> + Send,
{
    let mut link: Option<(P, ConversationId)> = None;
    let mut counters = Counters::default();
    let mut not_before: i64 = 0;
    let mut plan_cache: Option<(NotificationId, P::Plan)> = None;
    let mut paused = false;
    loop {
        if is_stopping(&mut stopping) {
            return Ok(());
        }
        if link.is_none() {
            match connect_until_stopped(&mut connect, &mut stopping, timing, state, paused).await {
                Some(connected) => {
                    let destination = destination_of(&connected.0, &connected.1);
                    report_queue(&worker, &destination).await;
                    publish(state, &counters, paused, Some(destination));
                    link = Some(connected);
                }
                None => return Ok(()),
            }
            continue;
        }
        let now = now_ms();
        if not_before > now {
            pause(until_delay(not_before, now), &mut stopping).await;
            continue;
        }
        let Some((provider, conversation)) = link.as_ref() else {
            continue;
        };
        let (i, c) = (provider.instance().clone(), conversation.clone());
        match worker.run(move |db| db.claim_next(&i, &c, now_ms())).await {
            Ok(Ok(Claim::Due(work))) => {
                let flow = deliver_one(
                    provider,
                    conversation,
                    &worker,
                    work,
                    &mut plan_cache,
                    &mut counters,
                    (&stopping, timing),
                )
                .await?;
                // A refusal keeps the sender paused until a message is accepted.
                if flow.reconnect {
                    paused = true;
                } else if counters.failures == 0 {
                    paused = false;
                }
                publish(
                    state,
                    &counters,
                    paused,
                    Some(destination_of(provider, conversation)),
                );
                if let Some(until) = flow.not_before {
                    not_before = not_before.max(until);
                }
                if flow.reconnect {
                    link = None;
                }
            }
            Ok(Ok(Claim::Wait(delay))) => pause(delay.min(MAX_SLEEP), &mut stopping).await,
            Ok(Ok(Claim::Idle)) => pause(timing.idle, &mut stopping).await,
            Ok(Err(error)) => {
                tracing::warn!(%error, "cannot read the notification queue; retrying");
                pause(timing.idle, &mut stopping).await;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read the notification queue; retrying");
                pause(timing.idle, &mut stopping).await;
            }
        }
    }
}

/// Publishes what status shows while connected. A refusal keeps `Paused`, and a
/// failed or rate-limited send is `Backoff` even on a fresh connection.
fn publish(
    state: &watch::Sender<Published>,
    counters: &Counters,
    paused: bool,
    destination: Option<Destination>,
) {
    let sender = if paused {
        SenderState::Paused
    } else if counters.failures > 0 || counters.throttles > 0 {
        SenderState::Backoff {
            failures: counters.failures.max(counters.throttles),
        }
    } else {
        SenderState::Ready
    };
    let _ = state.send_replace(Published {
        state: sender,
        destination,
    });
}

fn destination_of<P: MessagingProvider>(
    provider: &P,
    conversation: &ConversationId,
) -> Destination {
    Destination {
        instance: provider.instance().clone(),
        conversation: conversation.clone(),
    }
}

/// What status shows while connecting: a refusal keeps `Paused`, anything else is
/// counted attempts, with the last failure's reason.
fn connecting(paused: bool, attempts: u32, reason: Option<String>) -> SenderState {
    if paused {
        SenderState::Paused
    } else {
        SenderState::Connecting { attempts, reason }
    }
}

/// Connects until it succeeds or a stop is requested. Its failures back off on
/// their own counter, which deliveries do not share.
async fn connect_until_stopped<P, F, Fut>(
    connect: &mut F,
    stopping: &mut watch::Receiver<bool>,
    timing: Timing,
    state: &watch::Sender<Published>,
    paused: bool,
) -> Option<(P, ConversationId)>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(P, ConversationId), ConnectFailure>> + Send,
{
    let mut failures: u32 = 0;
    // Status text of the last failed attempt, kept while retrying. Cleared when the
    // failure concerns the token, which status reports with its own text.
    let mut reason: Option<String> = None;
    loop {
        if is_stopping(stopping) {
            return None;
        }
        let _ = state.send_replace(Published {
            state: connecting(paused, failures, reason.clone()),
            destination: None,
        });
        let attempt = connect();
        let outcome = tokio::select! {
            result = attempt => Some(result),
            _ = stopping.changed() => None,
        };
        match outcome {
            Some(Ok(connected)) => {
                tracing::info!("notification delivery is connected to the bot");
                return Some(connected);
            }
            Some(Err(failure)) => {
                failures = failures.saturating_add(1);
                // Published now, not after the pause, so the count is current while waiting.
                let shown = match &failure {
                    ConnectFailure::Credentials(_) => {
                        reason = None;
                        SenderState::CredentialsUnavailable
                    }
                    ConnectFailure::Unverified { status, .. } => {
                        reason = Some(status.clone());
                        connecting(paused, failures, reason.clone())
                    }
                };
                let _ = state.send_replace(Published {
                    state: shown,
                    destination: None,
                });
                tracing::error!(
                    %failure,
                    failures = failures,
                    "notification delivery cannot reach the bot yet; retrying"
                );
                pause(backoff(failures, timing), stopping).await;
            }
            None => return None,
        }
    }
}

/// Logs what this destination's queue holds. Notifications held for other
/// destinations are not sent, so they are reported rather than silently waiting.
async fn report_queue(worker: &Worker, destination: &Destination) {
    let destination = destination.clone();
    match worker
        .run(move |db| db.outbox_stats(Some((&destination.instance, &destination.conversation))))
        .await
    {
        Ok(Ok(stats)) => tracing::info!(
            active = stats.active,
            held = stats.held,
            failed = stats.failed,
            "notification queue; held rows belong to other destinations and are not sent"
        ),
        Ok(Err(error)) => tracing::warn!(%error, "cannot read the notification queue"),
        Err(error) => tracing::warn!(%error, "cannot read the notification queue"),
    }
}

/// How long status waits for the database. Status must answer while the database
/// is busy, so a slow read shows as unavailable instead of hanging.
const STATUS_WAIT: Duration = Duration::from_secs(1);

/// The queue counts status shows: the destination's own, or, with no usable
/// destination, every waiting notification as held. `None` when the database does
/// not answer in time.
pub(crate) async fn queue_counts(
    worker: &Worker,
    destination: Option<Destination>,
) -> Option<Stats> {
    let read = worker.run(move |db| {
        db.outbox_stats(destination.as_ref().map(|d| (&d.instance, &d.conversation)))
    });
    match tokio::time::timeout(STATUS_WAIT, read).await {
        Ok(Ok(Ok(stats))) => Some(stats),
        Ok(Ok(Err(error))) => {
            tracing::warn!(%error, "status cannot count the queue");
            None
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "status cannot count the queue");
            None
        }
        Err(_) => {
            tracing::warn!("status did not count the queue in time");
            None
        }
    }
}

/// The global notification preference for status, bounded like [`queue_counts`].
pub(crate) async fn notifications_enabled(worker: &Worker) -> Option<bool> {
    let read = worker.run(|db| db.notifications_enabled());
    match tokio::time::timeout(STATUS_WAIT, read).await {
        Ok(Ok(Ok(enabled))) => Some(enabled),
        Ok(Ok(Err(error))) => {
            tracing::warn!(%error, "status cannot read the notification preference");
            None
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "status cannot read the notification preference");
            None
        }
        Err(_) => {
            tracing::warn!("status did not read the notification preference in time");
            None
        }
    }
}

/// Sends one part of `work` and records what happened. `stopping` is checked
/// after the claim: a claimed notification that has not been sent is released,
/// not sent after a stop request.
async fn deliver_one<P: MessagingProvider>(
    provider: &P,
    conversation: &ConversationId,
    worker: &Worker,
    work: Work,
    cache: &mut Option<(NotificationId, P::Plan)>,
    counters: &mut Counters,
    (stopping, timing): (&watch::Receiver<bool>, Timing),
) -> Result<Flow, SenderError> {
    let Work {
        id,
        attempt,
        markdown,
        cursor,
    } = work;
    // The plan is a function of the content, so it is reused across the parts of
    // one notification instead of being rebuilt for every part.
    let plan = match cache.take() {
        Some((cached, plan)) if cached == id => plan,
        _ => match provider.plan(&markdown) {
            Ok(plan) => plan,
            Err(error) => {
                let settlement = Settlement::Failed {
                    cursor: None,
                    reason: error.to_string(),
                };
                commit(worker, &id, attempt, settlement, timing).await?;
                return Ok(Flow::default());
            }
        },
    };

    let before = match cursor {
        Some(stored) => Cursor::from_stored(stored),
        None => provider.start(&plan),
    };
    let (settlement, flow) = if provider.is_complete(&plan, &before) {
        (
            Settlement::Accepted {
                part: None,
                cursor: None,
                complete: true,
                next_ms: now_ms(),
            },
            Flow::default(),
        )
    } else if *stopping.borrow() {
        // Released unsent, with the position unchanged. It is not ambiguous: nothing
        // was sent.
        (
            Settlement::Retry {
                cursor: None,
                until_ms: now_ms(),
                ambiguous: false,
                reason: "stopped before sending; it is sent on the next start".to_owned(),
            },
            Flow::default(),
        )
    } else {
        let step = provider.send_next(conversation, &plan, &before).await;
        decide(provider, &plan, &before, step, counters, timing, now_ms())
    };

    if commit(worker, &id, attempt, settlement, timing).await? == Settled::Conflict {
        tracing::error!(
            "an accepted message's id belongs to another session; that notification is \
             failed and the rest of the queue continues"
        );
    }
    *cache = Some((id, plan));
    Ok(flow)
}

/// Turns the outcome of one step into what must be recorded, and what the sender
/// does next. `before` is the position the step started from.
fn decide<P: MessagingProvider>(
    provider: &P,
    plan: &P::Plan,
    before: &Cursor,
    step: Step,
    counters: &mut Counters,
    timing: Timing,
    now: i64,
) -> (Settlement, Flow) {
    let cursor = Some(step.cursor.as_stored().to_owned());
    let paced = now.saturating_add(millis(timing.pace));
    match step.outcome {
        Ok(sent) => {
            counters.failures = 0;
            counters.throttles = 0;
            let part = Part {
                units: sent.units,
                message_id: sent.message_id,
            };
            let flow = Flow {
                not_before: Some(paced),
                reconnect: false,
            };
            if step.cursor == *before {
                let reason = "the provider reported success without moving the position; the \
                              notification is failed so the same units are not sent again"
                    .to_owned();
                return (
                    Settlement::Halted {
                        part: Some(part),
                        cursor,
                        reason,
                    },
                    flow,
                );
            }
            let complete = provider.is_complete(plan, &step.cursor);
            (
                Settlement::Accepted {
                    part: Some(part),
                    cursor,
                    complete,
                    next_ms: paced,
                },
                flow,
            )
        }
        Err(error) => {
            let reason = error.to_string();
            let ambiguous = matches!(error, DeliveryError::Ambiguous { .. });
            let reconnect = matches!(error, DeliveryError::Paused { .. });
            match error {
                // A provider that states a wait is throttling, not failing. Without
                // a stated wait, throttles back off on their own counter.
                DeliveryError::RateLimited { retry_after } => {
                    // Never faster than the pace, so a zero wait cannot spin.
                    let wait = match retry_after {
                        Some(wait) => wait.max(timing.pace),
                        None => {
                            counters.throttles = counters.throttles.saturating_add(1);
                            backoff(counters.throttles, timing)
                        }
                    };
                    let until = now.saturating_add(millis(wait));
                    (
                        Settlement::Retry {
                            cursor,
                            until_ms: until,
                            ambiguous: false,
                            reason,
                        },
                        Flow {
                            not_before: Some(until),
                            reconnect: false,
                        },
                    )
                }
                // Restarts from the beginning only if nothing was delivered, so the
                // wait is the same as for any failure.
                DeliveryError::Stale { .. } => {
                    counters.failures = counters.failures.saturating_add(1);
                    let until = now.saturating_add(millis(backoff(counters.failures, timing)));
                    (
                        Settlement::Stale {
                            cursor,
                            reset: provider.start(plan).as_stored().to_owned(),
                            until_ms: until,
                            reason,
                        },
                        Flow {
                            not_before: Some(until),
                            reconnect: false,
                        },
                    )
                }
                // Permanent for this message. The next one still waits the pace, so
                // a run of rejections is not sent as a burst.
                DeliveryError::Rejected { .. } | DeliveryError::Formatting { .. } => (
                    Settlement::Failed { cursor, reason },
                    Flow {
                        not_before: Some(paced),
                        reconnect: false,
                    },
                ),
                DeliveryError::Transient { .. }
                | DeliveryError::Ambiguous { .. }
                | DeliveryError::Paused { .. } => {
                    counters.failures = counters.failures.saturating_add(1);
                    let until = now.saturating_add(millis(backoff(counters.failures, timing)));
                    (
                        Settlement::Retry {
                            cursor,
                            until_ms: until,
                            ambiguous,
                            reason,
                        },
                        Flow {
                            not_before: Some(until),
                            reconnect,
                        },
                    )
                }
            }
        }
    }
}

/// Records one outcome. A failed attempt to record it is retried with the same
/// settlement, never by sending again. Gives up after `timing.commit_tries`.
async fn commit(
    worker: &Worker,
    id: &NotificationId,
    attempt: i64,
    settlement: Settlement,
    timing: Timing,
) -> Result<Settled, SenderError> {
    let mut tries: u32 = 0;
    loop {
        tries = tries.saturating_add(1);
        let owned = *id;
        let job = settlement.clone();
        let reason = match worker.run(move |db| db.settle(&owned, attempt, job)).await {
            Ok(Ok(settled)) => return Ok(settled),
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        if tries >= timing.commit_tries {
            return Err(SenderError::Persistence { tries, reason });
        }
        tokio::time::sleep(backoff(tries, timing)).await;
    }
}

/// The delay after `failures` consecutive failures.
pub(crate) fn backoff(failures: u32, timing: Timing) -> Duration {
    let doublings = failures.saturating_sub(1).min(31);
    timing
        .initial_backoff
        .saturating_mul(1u32 << doublings)
        .min(timing.max_backoff)
}

/// Waits for `delay`, or until a stop is requested. A dropped sender also counts.
pub(crate) async fn pause(delay: Duration, stopping: &mut watch::Receiver<bool>) {
    tokio::select! {
        () = tokio::time::sleep(delay) => {}
        _ = stopping.changed() => {}
    }
}

pub(crate) fn is_stopping(stopping: &mut watch::Receiver<bool>) -> bool {
    *stopping.borrow() || stopping.has_changed().is_err()
}

fn until_delay(not_before: i64, now: i64) -> Duration {
    Duration::from_millis(not_before.saturating_sub(now).unsigned_abs()).min(MAX_SLEEP)
}

fn millis(delay: Duration) -> i64 {
    i64::try_from(delay.as_millis()).unwrap_or(i64::MAX)
}

pub(crate) fn now_ms() -> i64 {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_epoch.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        pin::Pin,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Instant,
    };

    use rusqlite::params;

    use super::*;
    use crate::{
        adapters::persistence::{Database, NewNotification},
        domain::{
            AbsolutePath, AgentKind, MessageId, NativeSession, NativeSessionId, Project, ProjectId,
            ProjectName, ProviderInstanceId, Session, SessionId,
        },
        messaging::{Markdown, Sent},
    };

    const INSTANCE: &str = "telegram:fake#1";
    /// Each unit is ten bytes, so the 23-byte notifications in these tests have three.
    const UNIT: usize = 10;

    /// A quick policy for tests: nothing waits for longer than a few milliseconds.
    fn quick() -> Timing {
        Timing {
            pace: Duration::ZERO,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(4),
            idle: Duration::from_millis(2),
            commit_tries: 3,
        }
    }

    enum Act {
        Accept,
        Slow(Duration),
        Fail {
            cursor: &'static str,
            error: DeliveryError,
        },
        /// Reports success but returns the position unchanged.
        Unmoved,
    }

    /// Plays a script of outcomes, one per send, and records what it was asked.
    /// Clones share the script and the counters.
    #[derive(Clone)]
    struct Fake {
        instance: ProviderInstanceId,
        script: Arc<Mutex<VecDeque<Act>>>,
        sends: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Fake {
        fn new(script: Vec<Act>) -> Self {
            Self {
                instance: ProviderInstanceId::new(INSTANCE).unwrap(),
                script: Arc::new(Mutex::new(script.into())),
                sends: Arc::new(AtomicUsize::new(0)),
                seen: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn sends(&self) -> usize {
            self.sends.load(Ordering::SeqCst)
        }
    }

    impl MessagingProvider for Fake {
        type Plan = usize;

        fn instance(&self) -> &ProviderInstanceId {
            &self.instance
        }

        fn plan(&self, content: &Markdown) -> Result<usize, DeliveryError> {
            Ok(content.as_str().len().div_ceil(UNIT))
        }

        fn start(&self, _plan: &usize) -> Cursor {
            Cursor::from_stored("0".to_owned())
        }

        fn is_complete(&self, plan: &usize, cursor: &Cursor) -> bool {
            cursor.as_stored().parse::<usize>().ok() == Some(*plan)
        }

        async fn send_next(
            &self,
            _conversation: &ConversationId,
            _plan: &usize,
            cursor: &Cursor,
        ) -> Step {
            let number = self.sends.fetch_add(1, Ordering::SeqCst) + 1;
            self.seen
                .lock()
                .unwrap()
                .push(cursor.as_stored().to_owned());
            let next: usize = cursor.as_stored().parse().unwrap_or(0);
            let act = self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Act::Accept);
            let accept = |next: usize| Step {
                cursor: Cursor::from_stored((next + 1).to_string()),
                outcome: Ok(Sent {
                    units: next..next + 1,
                    message_id: MessageId::new(number.to_string()).unwrap(),
                }),
            };
            match act {
                Act::Accept => accept(next),
                Act::Slow(delay) => {
                    tokio::time::sleep(delay).await;
                    accept(next)
                }
                Act::Fail { cursor, error } => Step {
                    cursor: Cursor::from_stored(cursor.to_owned()),
                    outcome: Err(error),
                },
                Act::Unmoved => Step {
                    cursor: Cursor::from_stored(cursor.as_stored().to_owned()),
                    outcome: Ok(Sent {
                        units: next..next + 1,
                        message_id: MessageId::new(number.to_string()).unwrap(),
                    }),
                },
            }
        }
    }

    type Connect =
        Pin<Box<dyn Future<Output = Result<(Fake, ConversationId), ConnectFailure>> + Send>>;

    fn conversation() -> ConversationId {
        ConversationId::new("42").unwrap()
    }

    /// A connect function that is refused `refusals` times, then hands out `fake`.
    fn connector(
        fake: Fake,
        refusals: usize,
        connects: Arc<AtomicUsize>,
    ) -> impl FnMut() -> Connect + Send + 'static {
        let mut refusals = refusals;
        move || {
            connects.fetch_add(1, Ordering::SeqCst);
            let result: Result<(Fake, ConversationId), ConnectFailure> = if refusals > 0 {
                refusals -= 1;
                Err(ConnectFailure::Unverified {
                    detail: "the bot is unreachable".to_owned(),
                    status: "the bot is unreachable".to_owned(),
                })
            } else {
                Ok((fake.clone(), conversation()))
            };
            let connect: Connect = Box::pin(async move { result });
            connect
        }
    }

    /// A database with one project and one session, owned by a worker.
    fn worker() -> (tempfile::TempDir, Arc<Worker>, SessionId) {
        let dir = tempfile::tempdir().unwrap();
        let mut database = Database::open(&dir.path().join("detachd.db")).unwrap();
        let project = Project {
            id: ProjectId::random(),
            name: ProjectName::new("app").unwrap(),
            path: AbsolutePath::new("/w/app").unwrap(),
            enabled: true,
        };
        database.add_project(&project).unwrap();
        let session = Session {
            id: SessionId::random(),
            project_id: project.id,
            native: NativeSession {
                agent: AgentKind::Claude,
                id: NativeSessionId::new("n1").unwrap(),
            },
            working_dir: AbsolutePath::new("/w/app").unwrap(),
        };
        database.record_session(&session).unwrap();
        let worker = Worker::spawn(database).unwrap();
        (dir, Arc::new(worker), session.id)
    }

    /// A second session in the same project, for ownership conflicts.
    async fn second_session(worker: &Worker) -> SessionId {
        worker
            .run(|db| {
                let project = db.projects().unwrap()[0].id;
                let session = Session {
                    id: SessionId::random(),
                    project_id: project,
                    native: NativeSession {
                        agent: AgentKind::Claude,
                        id: NativeSessionId::new("n2").unwrap(),
                    },
                    working_dir: AbsolutePath::new("/w/app").unwrap(),
                };
                db.record_session(&session).unwrap();
                session.id
            })
            .await
            .unwrap()
    }

    async fn queue(worker: &Worker, session: SessionId, text: &'static str) -> NotificationId {
        worker
            .run(move |db| {
                let content = Markdown::new(text).unwrap();
                let instance = ProviderInstanceId::new(INSTANCE).unwrap();
                let conversation = conversation();
                db.enqueue(
                    &NewNotification {
                        session: &session,
                        instance: &instance,
                        conversation: &conversation,
                        content: &content,
                    },
                    0,
                )
            })
            .await
            .unwrap()
            .unwrap()
    }

    async fn state_of(worker: &Worker, id: NotificationId) -> String {
        worker
            .run(move |db| {
                db.connection()
                    .query_row(
                        "SELECT state FROM outbox WHERE id = ?1",
                        [id.to_string()],
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap()
            })
            .await
            .unwrap()
    }

    async fn count(worker: &Worker, sql: &'static str) -> i64 {
        worker
            .run(move |db| {
                db.connection()
                    .query_row(sql, [], |row| row.get::<_, i64>(0))
                    .unwrap()
            })
            .await
            .unwrap()
    }

    /// Waits until the notification reaches `wanted`, or fails the test.
    async fn wait_for(worker: &Worker, id: NotificationId, wanted: &str) {
        for _ in 0..1000 {
            if state_of(worker, id).await == wanted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("the notification did not reach `{wanted}`");
    }

    /// Makes every commit that sets `committed` fail while blocked.
    async fn block_commits(worker: &Worker, blocked: bool) {
        let sql = if blocked {
            "CREATE TRIGGER block_commits BEFORE UPDATE OF committed ON outbox \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END"
        } else {
            "DROP TRIGGER block_commits"
        };
        worker
            .run(move |db| db.connection().execute_batch(sql).unwrap())
            .await
            .unwrap();
    }

    async fn wait_for_sends(fake: &Fake, at_least: usize) {
        while fake.sends() < at_least {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn fixed_connect(fake: Fake) -> impl FnMut() -> Connect + Send + 'static {
        connector(fake, 0, Arc::new(AtomicUsize::new(0)))
    }

    #[tokio::test]
    async fn a_failed_connection_is_shown_with_its_reason_until_it_connects() {
        let (_dir, worker, _session) = worker();
        let fake = Fake::new(vec![]);
        // Slow enough that the failed attempt is seen while it waits to retry.
        let slow = Timing {
            initial_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_millis(200),
            ..quick()
        };
        let delivery = Delivery::spawn(
            connector(fake.clone(), 1, Arc::new(AtomicUsize::new(0))),
            Arc::clone(&worker),
            slow,
        );
        let observer = delivery.observer();

        let mut shown = observer.published().state;
        for _ in 0..1000 {
            if matches!(
                shown,
                SenderState::Connecting {
                    reason: Some(_),
                    ..
                }
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
            shown = observer.published().state;
        }
        assert_eq!(
            shown,
            SenderState::Connecting {
                attempts: 1,
                reason: Some("the bot is unreachable".to_owned()),
            }
        );

        for _ in 0..1000 {
            if !matches!(observer.published().state, SenderState::Connecting { .. }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(
            !matches!(
                observer.published().state,
                SenderState::Connecting {
                    reason: Some(_),
                    ..
                }
            ),
            "a connected sender must not show a failed attempt's reason"
        );
        delivery.finish(Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn delivers_every_part_in_order_and_clears_the_content() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "twenty five bytes long!").await;
        let fake = Fake::new(vec![]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        wait_for(&worker, id, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(fake.sends(), 3);
        assert_eq!(
            count(&worker, "SELECT count(*) FROM delivered_parts").await,
            3
        );
        assert_eq!(
            count(&worker, "SELECT count(*) FROM message_mappings").await,
            3
        );
        assert_eq!(
            count(
                &worker,
                "SELECT count(*) FROM outbox WHERE content IS NOT NULL"
            )
            .await,
            0
        );
    }

    #[tokio::test]
    async fn a_failed_commit_is_retried_without_sending_again() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![]);
        let timing = Timing {
            commit_tries: 200,
            ..quick()
        };
        block_commits(&worker, true).await;

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), timing);
        wait_for_sends(&fake, 1).await;
        // Several commits fail while the accepted send is not yet recorded.
        tokio::time::sleep(Duration::from_millis(30)).await;
        block_commits(&worker, false).await;
        wait_for(&worker, id, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(fake.sends(), 1, "the message was sent once");
        assert_eq!(
            count(&worker, "SELECT count(*) FROM message_mappings").await,
            1
        );
    }

    /// Waits, up to a bound, until the published state satisfies `want`, and
    /// returns what was last published.
    async fn observed(observer: &Observer, want: impl Fn(&Published) -> bool) -> Published {
        for _ in 0..5000 {
            let published = observer.published();
            if want(&published) {
                return published;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        observer.published()
    }

    #[tokio::test]
    async fn a_connected_sender_publishes_its_destination_and_is_ready() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        let observer = delivery.observer();
        wait_for(&worker, id, "delivered").await;
        let shown = observed(&observer, |p| {
            p.state == SenderState::Ready && p.destination.is_some()
        })
        .await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(
            shown,
            Published {
                state: SenderState::Ready,
                destination: Some(Destination {
                    instance: ProviderInstanceId::new(INSTANCE).unwrap(),
                    conversation: conversation(),
                }),
            }
        );
    }

    #[tokio::test]
    async fn repeated_send_failures_are_shown_even_while_connected() {
        let (_dir, worker, session) = worker();
        queue(&worker, session, "short").await;
        let script = (0..200)
            .map(|_| Act::Fail {
                cursor: "html-rung",
                error: DeliveryError::Transient {
                    reason: "dropped".to_owned(),
                },
            })
            .collect();
        let fake = Fake::new(script);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        let observer = delivery.observer();
        let shown = observed(
            &observer,
            |p| matches!(p.state, SenderState::Backoff { failures } if failures >= 3),
        )
        .await;
        delivery.finish(Duration::from_secs(5)).await;

        assert!(
            matches!(shown.state, SenderState::Backoff { failures } if failures >= 3),
            "{shown:?}"
        );
        assert!(
            shown.destination.is_some(),
            "a connected sender names its destination"
        );
    }

    #[tokio::test]
    async fn missing_credentials_are_reported_until_they_are_fixed() {
        let (_dir, worker, session) = worker();
        queue(&worker, session, "short").await;
        let fake = Fake::new(vec![]);
        let fixed = Arc::new(AtomicBool::new(false));
        let connect = {
            let (fake, fixed) = (fake.clone(), Arc::clone(&fixed));
            move || -> Connect {
                let result = if fixed.load(Ordering::SeqCst) {
                    Ok((fake.clone(), conversation()))
                } else {
                    Err(ConnectFailure::Credentials(
                        "the token file is missing".to_owned(),
                    ))
                };
                Box::pin(async move { result })
            }
        };
        // Long enough that the state is seen between attempts.
        let timing = Timing {
            initial_backoff: Duration::from_millis(150),
            max_backoff: Duration::from_millis(150),
            ..quick()
        };

        let delivery = Delivery::spawn(connect, Arc::clone(&worker), timing);
        let observer = delivery.observer();
        let missing = observed(&observer, |p| {
            p.state == SenderState::CredentialsUnavailable
        })
        .await;
        assert_eq!(
            missing,
            Published {
                state: SenderState::CredentialsUnavailable,
                destination: None,
            }
        );

        fixed.store(true, Ordering::SeqCst);
        let connected = observed(&observer, |p| p.state == SenderState::Ready).await;
        delivery.finish(Duration::from_secs(5)).await;
        assert!(connected.destination.is_some(), "{connected:?}");
    }

    #[tokio::test]
    async fn a_sender_that_ends_unexpectedly_reads_as_failed() {
        let (_dir, worker, _session) = worker();
        let connect = || -> Connect { panic!("the connect function failed") };

        let delivery = Delivery::spawn(connect, Arc::clone(&worker), quick());
        let observer = delivery.observer();
        let shown = observed(&observer, |p| matches!(p.state, SenderState::Failed { .. })).await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(
            shown,
            Published {
                state: SenderState::Failed { reason: STOPPED },
                destination: None,
            }
        );
    }

    #[tokio::test]
    async fn an_unsaved_outcome_is_shown_as_a_failed_sender() {
        let (_dir, worker, session) = worker();
        queue(&worker, session, "short").await;
        let fake = Fake::new(vec![]);
        block_commits(&worker, true).await;

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        let observer = delivery.observer();
        let shown = observed(&observer, |p| matches!(p.state, SenderState::Failed { .. })).await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(
            shown,
            Published {
                state: SenderState::Failed { reason: UNSAVED },
                destination: None,
            }
        );
    }

    #[tokio::test]
    async fn a_refused_send_keeps_the_sender_paused_across_reconnects() {
        let (_dir, worker, session) = worker();
        queue(&worker, session, "short").await;
        let refusals = (0..20)
            .map(|_| Act::Fail {
                cursor: "html-rung",
                error: DeliveryError::Paused {
                    reason: "blocked".to_owned(),
                },
            })
            .collect();
        let fake = Fake::new(refusals);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        let observer = delivery.observer();
        let shown = observed(&observer, |p| p.state == SenderState::Paused).await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(shown.state, SenderState::Paused, "{shown:?}");
    }

    #[tokio::test]
    async fn an_unrecoverable_commit_stops_delivery_and_is_recovered_on_restart() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![]);
        block_commits(&worker, true).await;
        // Keep the sender half alive: dropping it would look like a stop request.
        let (_stop, stopping) = watch::channel(false);
        let (state, _observed) = watch::channel(Published {
            state: SenderState::Connecting {
                attempts: 0,
                reason: None,
            },
            destination: None,
        });

        let result = run(
            fixed_connect(fake.clone()),
            Arc::clone(&worker),
            stopping,
            quick(),
            &state,
        )
        .await;

        assert!(matches!(
            result,
            Err(SenderError::Persistence { tries: 3, .. })
        ));
        assert_eq!(fake.sends(), 1);
        assert_eq!(state_of(&worker, id).await, "sending");

        block_commits(&worker, false).await;
        let reclaimed = worker
            .run(|db| db.reclaim_in_flight().unwrap())
            .await
            .unwrap();
        assert_eq!(reclaimed, 1);
        let fake = Fake::new(vec![]);
        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        wait_for(&worker, id, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;
        assert_eq!(fake.sends(), 1, "the restart sends it again");
    }

    #[tokio::test]
    async fn a_failed_attempt_saves_the_fallback_position_it_reached() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![Act::Fail {
            cursor: "html-rung",
            error: DeliveryError::Transient {
                reason: "dropped".to_owned(),
            },
        }]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        wait_for(&worker, id, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        let seen = fake.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            ["0", "html-rung"],
            "the retry starts from the saved position"
        );
    }

    #[tokio::test]
    async fn a_stale_position_restarts_when_nothing_was_delivered() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![Act::Fail {
            cursor: "garbage",
            error: DeliveryError::Stale {
                reason: "the position changed".to_owned(),
            },
        }]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        wait_for(&worker, id, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(fake.sends(), 2);
    }

    #[tokio::test]
    async fn a_stale_position_fails_once_a_part_was_delivered() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "twenty five bytes long!").await;
        let fake = Fake::new(vec![
            Act::Accept,
            Act::Fail {
                cursor: "garbage",
                error: DeliveryError::Stale {
                    reason: "the position changed".to_owned(),
                },
            },
        ]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        wait_for(&worker, id, "failed").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(fake.sends(), 2, "the rest is not sent after a failure");
        assert_eq!(
            count(&worker, "SELECT count(*) FROM delivered_parts").await,
            1
        );
    }

    #[tokio::test]
    async fn an_unmoved_success_records_its_part_and_fails_without_resending() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![Act::Unmoved]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        wait_for(&worker, id, "failed").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(fake.sends(), 1, "the same units are not sent again");
        assert_eq!(
            count(&worker, "SELECT count(*) FROM delivered_parts").await,
            1
        );
        assert_eq!(
            count(&worker, "SELECT count(*) FROM message_mappings").await,
            1
        );
    }

    #[tokio::test]
    async fn a_rejected_notification_does_not_block_the_next_one() {
        let (_dir, worker, session) = worker();
        let first = queue(&worker, session, "rejected").await;
        let second = queue(&worker, session, "accepted").await;
        let fake = Fake::new(vec![Act::Fail {
            cursor: "0",
            error: DeliveryError::Rejected {
                reason: "too long".to_owned(),
            },
        }]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        wait_for(&worker, second, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(state_of(&worker, first).await, "failed");
    }

    #[tokio::test]
    async fn a_conflict_fails_one_notification_and_the_next_is_delivered() {
        let (_dir, worker, session) = worker();
        let other = second_session(&worker).await;
        // The first send is message "1", which already belongs to another session.
        worker
            .run(move |db| {
                db.connection()
                    .execute(
                        "INSERT INTO message_mappings \
                         (provider_instance, conversation_id, message_id, session_id) \
                         VALUES (?1, '42', '1', ?2)",
                        params![INSTANCE, other.to_string()],
                    )
                    .unwrap()
            })
            .await
            .unwrap();
        let first = queue(&worker, session, "clash").await;
        let second = queue(&worker, session, "fine").await;
        let fake = Fake::new(vec![]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        wait_for(&worker, second, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(state_of(&worker, first).await, "failed");
        assert_eq!(
            count(&worker, "SELECT count(*) FROM delivered_parts").await,
            1
        );
    }

    #[tokio::test]
    async fn stopping_before_a_claim_leaves_the_queue_alone() {
        let (_dir, worker, session) = worker();
        let fake = Fake::new(vec![]);
        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        delivery.finish(Duration::from_secs(5)).await;

        let id = queue(&worker, session, "later").await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert_eq!(fake.sends(), 0);
        assert_eq!(state_of(&worker, id).await, "queued");
    }

    #[tokio::test]
    async fn a_send_that_finishes_within_the_grace_period_is_recorded() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![Act::Slow(Duration::from_millis(10))]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        // Stop only once the send is under way, so the grace period is what is tested.
        wait_for_sends(&fake, 1).await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(state_of(&worker, id).await, "delivered");
    }

    #[tokio::test]
    async fn shutdown_during_a_send_recovers_it_as_possibly_ambiguous() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![Act::Slow(Duration::from_secs(60))]);

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), quick());
        wait_for_sends(&fake, 1).await;
        delivery.finish(Duration::from_millis(20)).await;

        assert_eq!(state_of(&worker, id).await, "sending");
        worker
            .run(|db| db.reclaim_in_flight().unwrap())
            .await
            .unwrap();
        let ambiguous: i64 = worker
            .run(move |db| {
                db.connection()
                    .query_row(
                        "SELECT ambiguous_count FROM outbox WHERE id = ?1",
                        [id.to_string()],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap()
            })
            .await
            .unwrap();
        assert_eq!(ambiguous, 1);
    }

    #[tokio::test]
    async fn shutdown_during_a_persistence_commit_recovers_the_attempt() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![]);
        block_commits(&worker, true).await;
        let timing = Timing {
            commit_tries: 10_000,
            ..quick()
        };

        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), timing);
        wait_for_sends(&fake, 1).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        delivery.finish(Duration::from_millis(20)).await;

        assert_eq!(state_of(&worker, id).await, "sending");
        assert_eq!(
            count(&worker, "SELECT count(*) FROM message_mappings").await,
            0
        );
        block_commits(&worker, false).await;
    }

    #[tokio::test]
    async fn stop_during_a_pending_connection_returns_promptly() {
        let (_dir, worker, _session) = worker();
        let connect = || -> Connect {
            Box::pin(std::future::pending::<
                Result<(Fake, ConversationId), ConnectFailure>,
            >())
        };
        let delivery = Delivery::spawn(connect, Arc::clone(&worker), quick());
        tokio::time::sleep(Duration::from_millis(5)).await;

        let started = Instant::now();
        delivery.finish(Duration::from_secs(5)).await;

        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn the_first_connection_can_fail_and_a_later_one_delivers() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![]);
        let connects = Arc::new(AtomicUsize::new(0));

        let delivery = Delivery::spawn(
            connector(fake.clone(), 2, Arc::clone(&connects)),
            Arc::clone(&worker),
            quick(),
        );
        wait_for(&worker, id, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(connects.load(Ordering::SeqCst), 3);
        assert_eq!(fake.sends(), 1);
    }

    #[tokio::test]
    async fn a_successful_connection_does_not_reset_failing_sends() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        // Each pause reconnects, and each reconnection succeeds. If a successful
        // connection cleared the failure count, every wait would be 20 ms and the
        // total would be about 60 ms. The counted waits are 20, 40 and 80 ms.
        let paused = || Act::Fail {
            cursor: "0",
            error: DeliveryError::Paused {
                reason: "down".to_owned(),
            },
        };
        let fake = Fake::new(vec![paused(), paused(), paused()]);
        let connects = Arc::new(AtomicUsize::new(0));
        let timing = Timing {
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_secs(1),
            ..quick()
        };

        let started = Instant::now();
        let delivery = Delivery::spawn(
            connector(fake.clone(), 0, Arc::clone(&connects)),
            Arc::clone(&worker),
            timing,
        );
        wait_for(&worker, id, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(connects.load(Ordering::SeqCst), 4);
        assert_eq!(fake.sends(), 4);
        assert!(started.elapsed() >= Duration::from_millis(140));
    }

    #[tokio::test]
    async fn a_paused_provider_is_reconnected_before_the_next_attempt() {
        let (_dir, worker, session) = worker();
        let id = queue(&worker, session, "short").await;
        let fake = Fake::new(vec![Act::Fail {
            cursor: "0",
            error: DeliveryError::Paused {
                reason: "token rejected".to_owned(),
            },
        }]);
        let connects = Arc::new(AtomicUsize::new(0));

        let delivery = Delivery::spawn(
            connector(fake.clone(), 0, Arc::clone(&connects)),
            Arc::clone(&worker),
            quick(),
        );
        wait_for(&worker, id, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(connects.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn accepted_notifications_are_spaced_by_the_pace() {
        let (_dir, worker, session) = worker();
        let first = queue(&worker, session, "one").await;
        let second = queue(&worker, session, "two").await;
        let fake = Fake::new(vec![]);
        let timing = Timing {
            pace: Duration::from_millis(60),
            ..quick()
        };

        let started = Instant::now();
        let delivery = Delivery::spawn(fixed_connect(fake.clone()), Arc::clone(&worker), timing);
        wait_for(&worker, second, "delivered").await;
        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(state_of(&worker, first).await, "delivered");
        assert!(started.elapsed() >= Duration::from_millis(60));
    }

    #[tokio::test]
    async fn the_sender_releases_the_database_before_finishing() {
        let (_dir, worker, _session) = worker();
        let fake = Fake::new(vec![]);
        let delivery = Delivery::spawn(fixed_connect(fake), Arc::clone(&worker), quick());
        assert!(Arc::strong_count(&worker) > 1);

        delivery.finish(Duration::from_secs(5)).await;

        assert_eq!(Arc::strong_count(&worker), 1);
    }

    fn decide_once(
        fake: &Fake,
        counters: &mut Counters,
        step: Step,
        timing: Timing,
        now: i64,
    ) -> (Settlement, Flow) {
        decide(
            fake,
            &1,
            &Cursor::from_stored("0".to_owned()),
            step,
            counters,
            timing,
            now,
        )
    }

    fn transient() -> Step {
        Step {
            cursor: Cursor::from_stored("0".to_owned()),
            outcome: Err(DeliveryError::Transient {
                reason: "down".to_owned(),
            }),
        }
    }

    #[test]
    fn repeated_failures_keep_growing_the_backoff_until_an_accepted_message() {
        let fake = Fake::new(vec![]);
        let mut counters = Counters::default();
        let timing = Timing::DEFAULT;
        let until = |settlement: Settlement| match settlement {
            Settlement::Retry { until_ms, .. } => until_ms,
            other => panic!("expected a retry, got {other:?}"),
        };

        let first = until(decide_once(&fake, &mut counters, transient(), timing, 0).0);
        let second = until(decide_once(&fake, &mut counters, transient(), timing, 0).0);
        let third = until(decide_once(&fake, &mut counters, transient(), timing, 0).0);
        assert_eq!([first, second, third], [1_000, 2_000, 4_000]);

        let accepted = Step {
            cursor: Cursor::from_stored("1".to_owned()),
            outcome: Ok(Sent {
                units: 0..1,
                message_id: MessageId::new("9").unwrap(),
            }),
        };
        decide_once(&fake, &mut counters, accepted, timing, 0);
        assert_eq!(counters.failures, 0);
        let restarted = until(decide_once(&fake, &mut counters, transient(), timing, 0).0);
        assert_eq!(restarted, 1_000);
    }

    #[test]
    fn a_provider_wait_may_exceed_the_backoff_cap_and_is_not_a_failure() {
        let fake = Fake::new(vec![]);
        let mut counters = Counters::default();
        let limited = Step {
            cursor: Cursor::from_stored("0".to_owned()),
            outcome: Err(DeliveryError::RateLimited {
                retry_after: Some(Duration::from_secs(600)),
            }),
        };

        let (settlement, flow) = decide_once(&fake, &mut counters, limited, Timing::DEFAULT, 0);

        assert_eq!(counters.failures, 0);
        assert_eq!(flow.not_before, Some(600_000));
        assert!(matches!(
            settlement,
            Settlement::Retry {
                until_ms: 600_000,
                ambiguous: false,
                ..
            }
        ));
    }

    #[test]
    fn throttling_without_a_stated_wait_backs_off_on_its_own_counter() {
        let fake = Fake::new(vec![]);
        let mut counters = Counters::default();
        let throttled = || Step {
            cursor: Cursor::from_stored("0".to_owned()),
            outcome: Err(DeliveryError::RateLimited { retry_after: None }),
        };

        let (first, _) = decide_once(&fake, &mut counters, throttled(), Timing::DEFAULT, 0);
        let (second, _) = decide_once(&fake, &mut counters, throttled(), Timing::DEFAULT, 0);

        assert!(matches!(
            first,
            Settlement::Retry {
                until_ms: 1_000,
                ..
            }
        ));
        assert!(matches!(
            second,
            Settlement::Retry {
                until_ms: 2_000,
                ..
            }
        ));
        assert_eq!(counters.failures, 0);
    }
}
