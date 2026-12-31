//! Polls the owner's messages and routes them. One poller runs per daemon, for the
//! configured provider.
//!
//! A fresh poll asks from offset zero, so updates that were never confirmed, even
//! from before a restart, come back. Each batch is routed and recorded in one
//! transaction. Only after that commit is it confirmed, with one short request
//! whose offset is the highest id of the batch plus one. That request can return
//! newer updates, which are processed the same way. No offset is stored, so an old
//! confirmation can never be reused after a long gap.
//!
//! Replies that belong to no session are sent after the commit. If the process
//! stops in between, the reply is lost but the message is not repeated: the
//! provider is not confirmed for it, so it is delivered again and then routed
//! again, and its replies follow.

use std::{future::Future, sync::Arc, time::Duration};

use tokio::{sync::watch, task::JoinHandle};

use crate::{
    adapters::persistence::{Direct, Worker},
    domain::{ConversationId, Reply},
    messaging::{
        DeliveryError, MAX_UPDATE_BATCH, Markdown, MessagingProvider, Update, Updates, deliver,
    },
    outbox::{ConnectFailure, Timing, backoff, is_stopping, now_ms, pause},
};

/// How long a fresh poll waits for the first update. Telegram answers as soon as
/// one arrives, so this only bounds how long a stop request can wait.
const LONG_POLL: Duration = Duration::from_secs(25);

/// A confirmation waits for nothing: it only says what has been recorded.
const CONFIRM: Duration = Duration::ZERO;

/// The running poller, and the means to stop it.
pub(crate) struct Poller {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Poller {
    /// Starts polling. `connect` is called until it returns a verified provider, and
    /// again after the provider asks for a new connection. Its error text is logged,
    /// so it must not contain secrets.
    pub(crate) fn spawn<P, F, Fut>(connect: F, worker: Arc<Worker>, timing: Timing) -> Self
    where
        P: MessagingProvider + Updates + 'static,
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(P, ConversationId), ConnectFailure>> + Send + 'static,
    {
        let (stop, stopping) = watch::channel(false);
        let task = tokio::spawn(run(connect, worker, stopping, timing));
        Self { stop, task }
    }

    /// Stops after the batch in hand: a batch being recorded finishes, and nothing
    /// new is fetched.
    pub(crate) fn request_stop(&self) {
        let _ = self.stop.send_replace(true);
    }

    /// Stops, then waits up to `grace` for the poller to finish. Past the grace
    /// period the task is aborted. A batch abandoned that way is not confirmed, so
    /// it is delivered again on the next start.
    pub(crate) async fn finish(mut self, grace: Duration) {
        self.request_stop();
        if tokio::time::timeout(grace, &mut self.task).await.is_err() {
            tracing::warn!(
                ?grace,
                "abandoning incoming message polling that did not finish in time"
            );
            self.task.abort();
            let _ = (&mut self.task).await;
        }
    }
}

/// Why a connected poll ended.
enum Ending {
    Stopped,
    /// The provider refused the connection, so the next step connects again.
    Reconnect,
}

/// The result of one request.
enum Fetched {
    Batch(Vec<Update>),
    /// Nothing was returned, and the request should be repeated later.
    Retry,
    Reconnect,
    Stop,
}

async fn run<P, F, Fut>(
    mut connect: F,
    worker: Arc<Worker>,
    mut stopping: watch::Receiver<bool>,
    timing: Timing,
) where
    P: MessagingProvider + Updates,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(P, ConversationId), ConnectFailure>> + Send,
{
    // Failed requests since the last success, across reconnections. This is what
    // stops a provider that accepts connections and refuses every request from
    // being retried in a tight loop.
    let mut failures: u32 = 0;
    loop {
        // The connection's conversation is the one already verified. Each reply names
        // its own conversation, which is the one it answers, so it is not kept here.
        let Some((provider, _)) = connect_until_stopped(&mut connect, &mut stopping, timing).await
        else {
            return;
        };
        match poll(&provider, &worker, &mut stopping, timing, &mut failures).await {
            Ending::Stopped => return,
            Ending::Reconnect => {}
        }
    }
}

/// Connects until it succeeds or a stop is requested. Failures back off.
async fn connect_until_stopped<P, F, Fut>(
    connect: &mut F,
    stopping: &mut watch::Receiver<bool>,
    timing: Timing,
) -> Option<(P, ConversationId)>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(P, ConversationId), ConnectFailure>> + Send,
{
    let mut failures: u32 = 0;
    loop {
        if is_stopping(stopping) {
            return None;
        }
        let outcome = tokio::select! {
            result = connect() => Some(result),
            _ = stopping.changed() => None,
        };
        match outcome {
            Some(Ok(connected)) => return Some(connected),
            Some(Err(failure)) => {
                failures = failures.saturating_add(1);
                tracing::error!(
                    %failure,
                    failures,
                    "incoming messages cannot be read yet; retrying"
                );
                pause(backoff(failures, timing), stopping).await;
            }
            None => return None,
        }
    }
}

/// Polls until a stop, or until the provider asks for a new connection.
async fn poll<P>(
    provider: &P,
    worker: &Worker,
    stopping: &mut watch::Receiver<bool>,
    timing: Timing,
    failures: &mut u32,
) -> Ending
where
    P: MessagingProvider + Updates,
{
    loop {
        // A fresh poll starts at offset zero, so unconfirmed updates come back.
        let mut batch = match fetch(provider, 0, LONG_POLL, stopping, timing, failures).await {
            Fetched::Batch(batch) => batch,
            Fetched::Retry => continue,
            Fetched::Reconnect => return Ending::Reconnect,
            Fetched::Stop => return Ending::Stopped,
        };
        while let Some(next) = batch.iter().map(|update| update.id).max() {
            // Not confirmed: the provider delivers the batch again, which is safe
            // because acceptance is idempotent.
            if record(provider, worker, batch).await.is_err() {
                pause(backoff(failures.saturating_add(1), timing), stopping).await;
                *failures = failures.saturating_add(1);
                break;
            }
            // The one confirmation that is also the next batch. Its id is the
            // highest one recorded, plus one.
            let Some(offset) = next.checked_add(1) else {
                break;
            };
            match fetch(provider, offset, CONFIRM, stopping, timing, failures).await {
                Fetched::Batch(newer) => batch = newer,
                Fetched::Retry => break,
                Fetched::Reconnect => return Ending::Reconnect,
                Fetched::Stop => return Ending::Stopped,
            }
        }
        if is_stopping(stopping) {
            return Ending::Stopped;
        }
    }
}

/// One request for updates. Failures back off, and a stop request is honoured
/// while waiting.
async fn fetch<P: Updates>(
    provider: &P,
    offset: i64,
    wait: Duration,
    stopping: &mut watch::Receiver<bool>,
    timing: Timing,
    failures: &mut u32,
) -> Fetched {
    if is_stopping(stopping) {
        return Fetched::Stop;
    }
    let outcome = tokio::select! {
        result = provider.fetch(offset, wait, MAX_UPDATE_BATCH) => Some(result),
        _ = stopping.changed() => None,
    };
    match outcome {
        None => Fetched::Stop,
        Some(Ok(batch)) => {
            *failures = 0;
            Fetched::Batch(batch)
        }
        Some(Err(error)) => {
            *failures = failures.saturating_add(1);
            tracing::warn!(%error, failures = *failures, "cannot read incoming messages; retrying");
            pause(retry_delay(&error, *failures, timing), stopping).await;
            if is_stopping(stopping) {
                return Fetched::Stop;
            }
            match error {
                DeliveryError::Paused { .. } => Fetched::Reconnect,
                _ => Fetched::Retry,
            }
        }
    }
}

/// How long to wait after a failed request. A provider that states a wait is obeyed
/// in full, as outbound delivery does: the normal backoff cap does not shorten it.
/// Otherwise the wait grows with consecutive failures. `pace` is the floor, so a
/// zero wait cannot spin.
fn retry_delay(error: &DeliveryError, failures: u32, timing: Timing) -> Duration {
    match error {
        DeliveryError::RateLimited {
            retry_after: Some(after),
        } => (*after).max(timing.pace),
        _ => backoff(failures, timing),
    }
}

/// Routes and records one batch in one transaction, then sends its direct replies.
/// `Err` means nothing was recorded, so the batch must not be confirmed.
async fn record<P: MessagingProvider>(
    provider: &P,
    worker: &Worker,
    batch: Vec<Update>,
) -> Result<(), ()> {
    let instance = provider.instance().clone();
    let directs = match worker
        .run(move |db| db.process_inbound(&instance, &batch, now_ms()))
        .await
    {
        Ok(Ok(directs)) => directs,
        Ok(Err(error)) => {
            tracing::error!(%error, "cannot record incoming messages; they will be delivered again");
            return Err(());
        }
        Err(error) => {
            tracing::error!(%error, "cannot record incoming messages; they will be delivered again");
            return Err(());
        }
    };
    for Direct {
        conversation,
        reply,
    } in directs
    {
        send_direct(provider, &conversation, reply).await;
    }
    Ok(())
}

/// Sends a reply that is not queued in any session. Best effort: a failure is
/// logged, and nothing is retried, since the reply belongs to no outcome.
async fn send_direct<P: MessagingProvider>(
    provider: &P,
    conversation: &ConversationId,
    reply: Reply,
) {
    let Ok(content) = Markdown::new(reply.text()) else {
        return;
    };
    let plan = match provider.plan(&content) {
        Ok(plan) => plan,
        Err(error) => {
            tracing::warn!(%error, "cannot format a reply to an incoming message");
            return;
        }
    };
    let (_, outcome) = deliver(provider, conversation, &plan, provider.start(&plan), |_| {}).await;
    if let Err(error) = outcome {
        tracing::warn!(%error, "a reply to an incoming message was not delivered");
    }
}

#[cfg(test)]
mod tests;
