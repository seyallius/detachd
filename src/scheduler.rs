//! Execution scheduler (Architecture §4.1). Starts the next queued prompt of each
//! free session as a managed Claude Code run, within a global concurrency limit,
//! and settles every outcome.
//!
//! Ordering and safety:
//!
//! - A session runs one prompt at a time, oldest first. The claim is durable before
//!   the process starts, and no claim is made for a session that is busy or
//!   uncertain.
//! - Native activity is checked before the claim. A check that cannot be made
//!   holds the session, so a claim never has to be undone.
//! - Every claimed run ends in a settlement while the daemon is up. A run that was
//!   claimed or running when the daemon stopped is uncertain, and is never replayed.
//! - Replies are queued bound to the run's destination, and replies to one
//!   destination are retried in order.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::{
    sync::watch,
    task::{JoinError, JoinHandle, JoinSet},
    time,
};

use crate::{
    adapters::{
        claude::{
            activity::{self, Activity},
            hook::EXECUTION_NONCE_ENV,
            run::{self as claude, Profile, Verdict},
            runner::{self, Finished, Stop},
        },
        persistence::{
            ClaimOutcome, ClaimedRun, Database, ExecutionError, Outcome, PendingReply,
            ProcessIdentity, REASON_API_ERROR, REASON_PERMISSION_DENIED, Worker,
        },
        process::{self, Identity},
    },
    domain::{AbsolutePath, Access, ExecutionId, NativeSessionId, SessionId, access},
    messaging::{Destination, Markdown},
};

/// How often the scheduler looks for work when nothing else wakes it.
const TICK: Duration = Duration::from_secs(1);

/// How long a session that is busy or unknown waits before its activity is checked
/// again, so a held session does not spawn a listing every tick.
const HOLD: Duration = Duration::from_secs(5);

/// How long a working directory may take to answer before the run is refused.
const DIRECTORY_CHECK: Duration = Duration::from_secs(5);

/// The longest the daemon waits for runs to settle at shutdown. A stopped run ends
/// within about ten seconds (SIGTERM, grace, SIGKILL, drain), so this covers it.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(20);

const NO_REPLY: &str = "Claude Code finished without reply text.";
const API_ERROR: &str =
    "Claude Code reported an API error. The run failed, and nothing was retried.";
/// Settlement attempts for one outcome, and the pause between them. Only a database
/// failure that may clear is retried, and the run is never executed again.
const SETTLE_ATTEMPTS: u32 = 3;
const SETTLE_PAUSE: Duration = Duration::from_millis(100);

const CANCELLED: &str =
    "The run was stopped before it finished. Changes it had already made are not undone.";

/// How the scheduler runs managed prompts.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The Claude Code executable.
    pub binary: PathBuf,
    pub profile: Profile,
    /// The most runs at once, across all sessions. At least one.
    pub concurrency: usize,
}

/// The owner of a running scheduler.
pub struct Handle {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

/// Starts the scheduler on the current runtime.
pub fn spawn(database: Arc<Worker>, settings: Settings) -> Handle {
    let (stop, stopping) = watch::channel(false);
    let task = tokio::spawn(Scheduler::new(database, settings, stopping.clone()).run());
    Handle { stop, task }
}

impl Handle {
    /// Stops claiming and asks every run to stop. Waits up to `grace` for them to
    /// settle. After that the scheduler is aborted, and anything still running is
    /// recovered as uncertain at the next start.
    pub async fn finish(self, grace: Duration) {
        let _ = self.stop.send(true);
        let abort = self.task.abort_handle();
        if time::timeout(grace, self.task).await.is_err() {
            abort.abort();
            tracing::warn!("some executions did not settle before shutdown");
        }
    }
}

/// Settles what a previous daemon left behind. Runs under the instance locks, before
/// the scheduler starts. A recorded leader is stopped only while it still matches
/// its identity and marker. Every process carrying the run's marker is then stopped,
/// so descendants survive neither a dead leader nor a daemon crash.
pub fn recover_interrupted_runs(database: &mut Database) -> Result<usize, ExecutionError> {
    for run in database.interrupted_runs()? {
        if let Some(recorded) = &run.identity {
            let identity = Identity {
                pid: recorded.pid,
                start_ticks: recorded.start_ticks,
                boot_id: recorded.boot_id.clone(),
            };
            let signalled =
                process::signal_recorded(&identity, EXECUTION_NONCE_ENV, &run.nonce, libc::SIGKILL);
            if let Err(error) = signalled {
                tracing::error!(%error, "a process of an interrupted run could not be stopped");
            }
        }
        if let Err(error) = process::signal_marked(EXECUTION_NONCE_ENV, &run.nonce, libc::SIGKILL) {
            tracing::error!(%error, "a process of an interrupted run could not be stopped");
        }
    }
    database.recover_interrupted(crate::outbox::now_ms())
}

struct Scheduler {
    database: Arc<Worker>,
    settings: Settings,
    stopping: watch::Receiver<bool>,
    runs: JoinSet<(ExecutionId, Option<Ending>)>,
    stops: HashMap<ExecutionId, watch::Sender<bool>>,
    /// The run each task belongs to, so a task that panics can still be settled.
    tasks: HashMap<tokio::task::Id, ExecutionId>,
    /// Outcomes that could not be settled. They are retried on each pass, and the run
    /// is never executed again.
    unsettled: Vec<(ExecutionId, Ending)>,
    /// Sessions that were held, and until when they are not checked again.
    held: HashMap<SessionId, time::Instant>,
    /// The last activity found for each held session, so a change is reported once.
    reported: HashMap<SessionId, Activity>,
}

impl Scheduler {
    fn new(database: Arc<Worker>, settings: Settings, stopping: watch::Receiver<bool>) -> Self {
        Self {
            database,
            settings,
            stopping,
            runs: JoinSet::new(),
            stops: HashMap::new(),
            tasks: HashMap::new(),
            unsettled: Vec::new(),
            held: HashMap::new(),
            reported: HashMap::new(),
        }
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                () = stop_requested(&mut self.stopping) => break,
                () = time::sleep(TICK) => {}
                Some(joined) = self.runs.join_next_with_id(), if !self.runs.is_empty() => {
                    self.record(joined).await;
                }
            }
            self.pass().await;
        }
        for stop in self.stops.values() {
            let _ = stop.send(true);
        }
        while let Some(joined) = self.runs.join_next_with_id().await {
            self.record(joined).await;
        }
        self.retry_unsettled().await;
        if !self.unsettled.is_empty() {
            tracing::error!(
                count = self.unsettled.len(),
                "some outcomes could not be settled; they are recovered as uncertain at the next start"
            );
        }
    }

    /// Records a run that ended. The run's task has already tried to settle it, so
    /// only an outcome that could not be recorded is kept. A task that ended without an
    /// outcome, by panic or abort, is recorded as uncertain, since what it did is not
    /// known.
    async fn record(
        &mut self,
        joined: Result<(tokio::task::Id, (ExecutionId, Option<Ending>)), JoinError>,
    ) {
        match joined {
            Ok((task, (id, kept))) => {
                self.tasks.remove(&task);
                self.stops.remove(&id);
                if let Some(ending) = kept {
                    self.keep(id, ending);
                }
            }
            Err(error) => {
                tracing::error!(%error, "a run task ended without an outcome");
                let Some(id) = self.tasks.remove(&error.id()) else {
                    return;
                };
                self.stops.remove(&id);
                let ending = Ending::Uncertain {
                    reason: "task_failed",
                    reply: text(&uncertain_text("task_failed"), NO_REPLY),
                };
                if let Some(ending) = settle_outcome(&self.database, id, ending).await {
                    self.keep(id, ending);
                }
            }
        }
    }

    fn keep(&mut self, id: ExecutionId, ending: Ending) {
        tracing::error!(
            %id,
            "an outcome could not be recorded; it is retried on each pass, and its session stays held"
        );
        self.unsettled.push((id, ending));
    }

    /// Tries the outcomes that could not be recorded before. Each is recorded, or kept,
    /// without running its prompt again.
    async fn retry_unsettled(&mut self) {
        for (id, ending) in std::mem::take(&mut self.unsettled) {
            if let Some(ending) = settle_outcome(&self.database, id, ending).await {
                self.keep(id, ending);
            }
        }
    }

    async fn pass(&mut self) {
        self.stops.retain(|_, stop| !stop.is_closed());
        self.reap_adopted().await;
        self.retry_unsettled().await;
        self.retry_replies().await;
        self.request_cancels().await;
        self.start_runs().await;
    }

    async fn retry_replies(&self) {
        let Some(pending) = query(&self.database, |db| db.pending_replies()).await else {
            return;
        };
        // A refused reply holds back later replies to the same destination, and only
        // those, so the owner's order is kept and other destinations still flow.
        let mut held: Vec<Destination> = Vec::new();
        for PendingReply { id, destination } in pending {
            if held.contains(&destination) {
                continue;
            }
            let now = crate::outbox::now_ms();
            match self
                .database
                .run(move |db| db.retry_pending_reply(&id, now))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::info!(%error, "a reply is still waiting for room in the queue");
                    held.push(destination);
                }
                Err(_) => {
                    tracing::error!("the database worker failed while retrying a reply");
                    held.push(destination);
                }
            }
        }
    }

    /// Reaps the orphans this daemon adopted as a subreaper, so that a process killed
    /// after its run ended does not stay a zombie. Runs off the async workers.
    async fn reap_adopted(&self) {
        match tokio::task::spawn_blocking(runner::reap_orphans).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "exited processes could not be reaped"),
            Err(error) => tracing::warn!(%error, "exited processes could not be reaped"),
        }
    }

    async fn request_cancels(&self) {
        let Some(ids) = query(&self.database, |db| db.cancel_requests()).await else {
            return;
        };
        for id in ids {
            if let Some(stop) = self.stops.get(&id) {
                let _ = stop.send(true);
            }
        }
    }

    async fn start_runs(&mut self) {
        let free = self.settings.concurrency.saturating_sub(self.runs.len());
        if free == 0 {
            return;
        }
        // An outcome that cannot be recorded means the database is failing, or a run is
        // in a state no outcome can reach. Starting other runs would hide that, so none
        // start until it is resolved.
        if !self.unsettled.is_empty() {
            return;
        }
        let Some(sessions) = query(&self.database, |db| db.sessions_with_queued()).await else {
            return;
        };
        let mut started = 0;
        for session in sessions {
            if started == free || *self.stopping.borrow() {
                break;
            }
            if self
                .held
                .get(&session)
                .is_some_and(|until| *until > time::Instant::now())
            {
                continue;
            }
            let Some((native, dir)) =
                query(&self.database, move |db| db.session_target(&session)).await
            else {
                continue;
            };
            // A stop interrupts the listing, and the claim then never happens.
            let activity = tokio::select! {
                activity = activity::check(&self.settings.binary, &native, dir.as_path()) => activity,
                () = stop_requested(&mut self.stopping) => break,
            };
            if activity != Activity::Free {
                if self.reported.insert(session, activity) != Some(activity) {
                    match activity {
                        Activity::Unknown => tracing::warn!(
                            session = %session,
                            "cannot check whether a native instance uses this session, so its prompt stays queued; \
                             if Claude Code is not on the daemon's PATH, set execution.claude"
                        ),
                        _ => tracing::info!(
                            session = %session,
                            "a prompt waits: a native instance is using its session"
                        ),
                    }
                }
                self.held.insert(session, time::Instant::now() + HOLD);
                continue;
            }
            self.reported.remove(&session);
            let now = crate::outbox::now_ms();
            match query(&self.database, move |db| {
                db.claim_next_execution(&session, now)
            })
            .await
            {
                Some(ClaimOutcome::Claimed(run)) => {
                    self.held.remove(&session);
                    self.spawn_run(run);
                    started += 1;
                }
                Some(ClaimOutcome::Held(_) | ClaimOutcome::Nothing) | None => {}
            }
        }
        self.held.retain(|_, until| *until > time::Instant::now());
    }

    fn spawn_run(&mut self, run: ClaimedRun) {
        let (stop, stopping) = watch::channel(false);
        let id = run.id;
        self.stops.insert(id, stop);
        let database = Arc::clone(&self.database);
        let binary = self.settings.binary.clone();
        let profile = self.settings.profile;
        let task = self.runs.spawn(async move {
            let ending = execute(&database, &binary, profile, &run, stopping).await;
            (id, settle_outcome(&database, id, ending).await)
        });
        self.tasks.insert(task.id(), id);
    }
}

/// How a run ended, as it is settled.
#[derive(Debug, Clone)]
enum Ending {
    Completed(Markdown),
    Failed {
        reason: &'static str,
        reply: Option<Markdown>,
    },
    Cancelled {
        reason: &'static str,
        reply: Option<Markdown>,
    },
    Uncertain {
        reason: &'static str,
        reply: Markdown,
    },
}

/// Runs one claimed prompt. Every path returns an ending, so the caller always
/// settles the run.
async fn execute(
    database: &Worker,
    binary: &Path,
    profile: Profile,
    run: &ClaimedRun,
    stopping: watch::Receiver<bool>,
) -> Ending {
    if let Err(reason) = authorization(database, &run.working_dir).await {
        return failed(reason);
    }
    if *stopping.borrow() {
        return cancelled("cancelled");
    }
    if !claude::is_session_uuid(&run.native) {
        return failed("native_session_invalid");
    }
    let command = claude::command(
        binary,
        claude::Run {
            native: &run.native,
            resume: run.resume,
            profile,
            nonce: &run.nonce,
        },
        run.working_dir.as_path(),
    );
    let marker = runner::Marker {
        name: EXECUTION_NONCE_ENV,
        value: run.nonce.clone(),
    };
    let started = match runner::start(command, marker) {
        Ok(started) => started,
        Err(_) => return failed("not_started"),
    };
    let identity = match started.identity() {
        Ok(identity) => identity,
        Err(_) => return unrecorded(reap(started).await),
    };
    let recorded = ProcessIdentity {
        pid: identity.pid,
        start_ticks: identity.start_ticks,
        boot_id: identity.boot_id,
    };
    let id = run.id;
    let marked = query(database, move |db| db.mark_running(&id, &recorded)).await;
    if marked.is_none() {
        return unrecorded(reap(started).await);
    }
    let finished = started
        .finish(run.prompt.clone().into_bytes(), stopping)
        .await;
    ending_for(&finished, &run.native)
}

/// Stops a process that must not keep running, then waits for it to end. Returns
/// whether everything was confirmed stopped.
async fn reap(started: runner::Started) -> bool {
    let (_stop, stopping) = watch::channel(true);
    started.finish(Vec::new(), stopping).await.contained
}

/// The ending of a run whose process could not be recorded. It never ran with its
/// prompt, unless something is still running, which makes the outcome uncertain.
fn unrecorded(contained: bool) -> Ending {
    if contained {
        failed("not_recorded")
    } else {
        containment_failed()
    }
}

fn containment_failed() -> Ending {
    Ending::Uncertain {
        reason: "containment_failed",
        reply: text(&uncertain_text("containment_failed"), NO_REPLY),
    }
}

/// The ending of a process that has finished. A valid result is kept even if the
/// run was stopped afterwards, because the work is already reported. Without one, a
/// stopped run is cancelled, and a run that ended without a readable result is
/// uncertain.
fn ending_for(finished: &Finished, native: &NativeSessionId) -> Ending {
    let verdict = claude::classify(
        finished.exit,
        &finished.stdout,
        finished.stdout_incomplete,
        &finished.stderr,
        native,
    );
    // A run whose processes could not all be confirmed stopped may still be changing
    // things, so its session is held whatever the output says. A valid reply is still
    // shown, after the notice.
    if !finished.contained {
        let body = match &verdict {
            Verdict::Completed { reply } => format!(
                "{}\n\nIts reply follows.\n\n{reply}",
                uncertain_text("containment_failed")
            ),
            _ => uncertain_text("containment_failed"),
        };
        return Ending::Uncertain {
            reason: "containment_failed",
            reply: text(&body, NO_REPLY),
        };
    }
    match (verdict, finished.stop) {
        (Verdict::Completed { reply }, _) => Ending::Completed(text(&reply, NO_REPLY)),
        (Verdict::PermissionDenied { reply, denied }, _) => Ending::Failed {
            reason: REASON_PERMISSION_DENIED,
            reply: Some(text(&denial_text(denied, &reply), NO_REPLY)),
        },
        (Verdict::ApiError, _) => Ending::Failed {
            reason: REASON_API_ERROR,
            reply: Some(text(API_ERROR, API_ERROR)),
        },
        (_, Some(stop)) => cancelled(match stop {
            Stop::Cancelled => "cancelled",
            Stop::TimedOut => "timed_out",
        }),
        (Verdict::Failed { reason }, None) => failed(reason),
        (Verdict::Uncertain { reason }, None) => Ending::Uncertain {
            reason,
            reply: text(&uncertain_text(reason), NO_REPLY),
        },
    }
}

fn failed(reason: &'static str) -> Ending {
    Ending::Failed {
        reason,
        reply: Some(text(
            &format!("The run failed ({reason}). Nothing was retried."),
            NO_REPLY,
        )),
    }
}

fn cancelled(reason: &'static str) -> Ending {
    Ending::Cancelled {
        reason,
        reply: Some(text(CANCELLED, CANCELLED)),
    }
}

/// The owner's notice for a run whose tool calls were refused. It says so before the
/// reply, since a refused write may leave the work unfinished.
fn denial_text(denied: usize, reply: &str) -> String {
    format!(
        "Claude Code denied {denied} tool call(s) in this run's profile, so the work may be \
         incomplete. Its reply follows.\n\n{reply}"
    )
}

fn uncertain_text(reason: &str) -> String {
    format!(
        "The run's outcome could not be confirmed ({reason}). It will not run again \
         automatically, and its session is held until the outcome is resolved."
    )
}

/// Notification text for a reply. Blank text is replaced by `fallback`, so the owner
/// is told about every outcome.
fn text(reply: &str, fallback: &str) -> Markdown {
    match Markdown::new(reply) {
        Ok(markdown) => markdown,
        Err(_) => Markdown::new(fallback).expect("the fallback notification text is never blank"),
    }
}

/// Why one settlement attempt failed. A transient failure may clear, so it is retried.
enum SettleFailure {
    Transient(String),
    Permanent(String),
}

async fn settle_once(
    database: &Worker,
    id: ExecutionId,
    ending: Ending,
) -> Result<(), SettleFailure> {
    let now = crate::outbox::now_ms();
    let settled = database
        .run(move |db| match &ending {
            Ending::Completed(reply) => db.settle_execution(&id, Outcome::Completed { reply }, now),
            Ending::Failed { reason, reply } => db.settle_execution(
                &id,
                Outcome::Failed {
                    reason,
                    reply: reply.as_ref(),
                },
                now,
            ),
            Ending::Cancelled { reason, reply } => db.settle_execution(
                &id,
                Outcome::Cancelled {
                    reason,
                    reply: reply.as_ref(),
                },
                now,
            ),
            Ending::Uncertain { reason, reply } => {
                db.settle_execution(&id, Outcome::Uncertain { reason, reply }, now)
            }
        })
        .await;
    match settled {
        Ok(Ok(settled)) => {
            if let Err(error) = settled.response {
                // Either kept for a retry, or refused outright. The outcome is recorded.
                tracing::warn!(%error, "a reply was not queued; see the execution's outcome");
            }
            Ok(())
        }
        Ok(Err(error @ ExecutionError::Sqlite(_))) => {
            Err(SettleFailure::Transient(error.to_string()))
        }
        Ok(Err(error)) => Err(SettleFailure::Permanent(error.to_string())),
        Err(error) => Err(SettleFailure::Permanent(format!("{error:?}"))),
    }
}

/// Writes the ending, retrying a transient database failure. Settling is idempotent:
/// a retry after an ambiguous commit finds the same outcome and changes nothing, so
/// no reply is queued twice.
async fn settle(database: &Worker, id: ExecutionId, ending: &Ending) -> Result<(), String> {
    let mut attempt = 1;
    loop {
        match settle_once(database, id, ending.clone()).await {
            Ok(()) => return Ok(()),
            Err(SettleFailure::Transient(error)) if attempt < SETTLE_ATTEMPTS => {
                tracing::warn!(%id, %error, attempt, "settling an outcome failed; retrying");
                attempt += 1;
                time::sleep(SETTLE_PAUSE).await;
            }
            Err(SettleFailure::Transient(error) | SettleFailure::Permanent(error)) => {
                return Err(error);
            }
        }
    }
}

/// Records an ending, and returns it back only when it cannot be recorded, so that the
/// scheduler keeps it for a later pass.
///
/// A run already in a final state is left as it is: the outcome is dropped with an
/// error log, and nothing is stuck. A run still unfinished is recorded as uncertain
/// with `settlement_failed`, which holds its session for the owner. If that fails too,
/// the outcome is returned. A failed state read returns it too, since the run may
/// still be unfinished.
async fn settle_outcome(database: &Worker, id: ExecutionId, ending: Ending) -> Option<Ending> {
    let Err(error) = settle(database, id, &ending).await else {
        return None;
    };
    let state = match run_state(database, id).await {
        Ok(state) => state,
        Err(_) => return Some(ending),
    };
    match state.as_deref() {
        Some("claimed" | "running") => {}
        other => {
            tracing::error!(
                %id,
                %error,
                state = ?other,
                "an outcome was dropped: its run is not waiting for one"
            );
            return None;
        }
    }
    let fallback = Ending::Uncertain {
        reason: "settlement_failed",
        reply: text(&uncertain_text("settlement_failed"), NO_REPLY),
    };
    match settle(database, id, &fallback).await {
        Ok(()) => {
            tracing::error!(%id, %error, "an outcome could not be recorded, so the run is recorded as uncertain");
            None
        }
        Err(_) => Some(ending),
    }
}

/// The recorded state of a run, or `None` when there is no such run.
async fn run_state(database: &Worker, id: ExecutionId) -> Result<Option<String>, String> {
    use rusqlite::OptionalExtension;

    database
        .run(move |db| {
            db.connection()
                .query_row(
                    "SELECT state FROM executions WHERE id = ?1",
                    [id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await
        .map_err(|error| format!("{error:?}"))?
        .map_err(|error| error.to_string())
}

/// Runs a query on the database thread. A failure is logged and reported as `None`,
/// so the scheduler carries on with the next pass.
async fn query<T, F>(database: &Worker, job: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(&mut Database) -> Result<T, ExecutionError> + Send + 'static,
{
    match database.run(job).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(error)) => {
            tracing::error!(%error, "an execution query failed");
            None
        }
        Err(_) => {
            tracing::error!("the database worker failed during an execution query");
            None
        }
    }
}

/// Whether `dir` is still a directory. The check runs off the async workers, and a
/// slow filesystem only delays this run's refusal.
/// Re-checks at execution time that the session's directory still resolves to the
/// path it was recorded with, and that its most specific project is enabled. Returns
/// the reason a run must not start: a directory that is gone, stalled or moved, a
/// project that is disabled or no longer registered, or a database that cannot say.
async fn authorization(database: &Worker, dir: &AbsolutePath) -> Result<(), &'static str> {
    let probe = dir.clone();
    let resolved = tokio::task::spawn_blocking(move || std::fs::canonicalize(probe.as_path()));
    let found = match time::timeout(DIRECTORY_CHECK, resolved).await {
        Ok(Ok(Ok(found))) => found,
        _ => return Err("directory_unavailable"),
    };
    if found != dir.as_path() {
        return Err("directory_moved");
    }
    let dir = dir.clone();
    let allowed = query(database, move |db| {
        let projects = db.projects().map_err(ExecutionError::Store)?;
        Ok(matches!(access(projects, &dir), Access::Allowed(_)))
    })
    .await;
    match allowed {
        Some(true) => Ok(()),
        Some(false) => Err("not_authorized"),
        None => Err("authorization_unavailable"),
    }
}

/// Resolves once a stop has been requested. A dropped sender cannot request one.
async fn stop_requested(stopping: &mut watch::Receiver<bool>) {
    if stopping.wait_for(|stopped| *stopped).await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::process::{CommandExt, ExitStatusExt},
        path::{Path, PathBuf},
        process::Command,
    };

    use super::*;
    use crate::adapters::{claude::run::Exit, persistence::Database};

    const PROJECT: &str = "00000000-0000-4000-8000-0000000000c1";
    const SESSION: &str = "00000000-0000-4000-8000-0000000000a1";
    const RUN: &str = "00000000-0000-4000-8000-0000000000b1";
    const NATIVE: &str = "3f1c5a2e-8d4b-4c6a-9e7f-0a1b2c3d4e5f";
    const SESSION_TWO: &str = "00000000-0000-4000-8000-0000000000a2";
    const RUN_TWO: &str = "00000000-0000-4000-8000-0000000000b2";
    const NATIVE_TWO: &str = "7a9d2c4e-1b3f-4e5a-8c6d-2f4e6a8b0c1d";
    const NOW: i64 = 1_000;

    fn fake_claude() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude/bin/fake-claude-run")
    }

    fn hex(path: &Path) -> String {
        path.as_os_str()
            .as_encoded_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The directory as the project registry stores it. Only the parent is resolved,
    /// so a symlinked temp root is not mistaken for a moved directory, while a symlink
    /// inside the test directory keeps its own path.
    fn project_dir(dir: &Path) -> PathBuf {
        let parent = dir.parent().unwrap().canonicalize().unwrap();
        parent.join(dir.file_name().unwrap())
    }

    /// A database with one enabled project in `dir`, one session there and one queued
    /// prompt for it.
    fn seeded(dir: &Path) -> (tempfile::TempDir, Database) {
        let root = tempfile::tempdir().unwrap();
        let db = Database::open(&root.path().join("detachd.db")).unwrap();
        let dir = hex(&project_dir(dir));
        db.connection()
            .execute_batch(&format!(
                "INSERT INTO projects (id, name, path) VALUES ('{PROJECT}', 'app', x'{dir}');
                 INSERT INTO sessions (id, project_id, agent, native_session_id, working_dir)
                     VALUES ('{SESSION}', '{PROJECT}', 'claude', '{NATIVE}', x'{dir}');
                 INSERT INTO executions (id, session_id, project_id, provider_instance,
                     conversation_id, prompt_message_id, prompt, nonce, created_ms)
                     VALUES ('{RUN}', '{SESSION}', '{PROJECT}', 'telegram:test#1', '42', 'm1',
                             'do it', 'nonce-1', 0);"
            ))
            .unwrap();
        (root, db)
    }

    fn queued(dir: &Path) -> (tempfile::TempDir, Worker) {
        let (root, db) = seeded(dir);
        (root, Worker::spawn(db).unwrap())
    }

    /// Adds a second session in the project directory, with no prompt yet.
    async fn add_session(worker: &Worker, dir: &Path, session: &str, native: &str) {
        let dir = hex(&project_dir(dir));
        let sql = format!(
            "INSERT INTO sessions (id, project_id, agent, native_session_id, working_dir)
             VALUES ('{session}', '{PROJECT}', 'claude', '{native}', x'{dir}');"
        );
        worker
            .run(move |db| db.connection().execute_batch(&sql).unwrap())
            .await
            .unwrap();
    }

    /// Queues a prompt in `session`, after any already queued there.
    async fn add_prompt(worker: &Worker, session: &str, run: &str, nonce: &str) {
        let sql = format!(
            "INSERT INTO executions (id, session_id, project_id, provider_instance,
                 conversation_id, prompt_message_id, prompt, nonce, created_ms)
             VALUES ('{run}', '{session}', '{PROJECT}', 'telegram:test#1', '42', 'm2',
                     'second', '{nonce}', 1);"
        );
        worker
            .run(move |db| db.connection().execute_batch(&sql).unwrap())
            .await
            .unwrap();
    }

    fn session() -> SessionId {
        SESSION.parse().unwrap()
    }

    async fn claim(worker: &Worker) -> ClaimedRun {
        let session = session();
        match worker
            .run(move |db| db.claim_next_execution(&session, NOW))
            .await
            .unwrap()
            .unwrap()
        {
            ClaimOutcome::Claimed(run) => run,
            other => panic!("expected a claim, got {other:?}"),
        }
    }

    async fn state_of(worker: &Worker, run: &str) -> String {
        let run = run.to_owned();
        worker
            .run(move |db| {
                db.connection()
                    .query_row("SELECT state FROM executions WHERE id = ?1", [run], |row| {
                        row.get(0)
                    })
                    .unwrap()
            })
            .await
            .unwrap()
    }

    async fn queued_count(worker: &Worker) -> i64 {
        worker
            .run(|db| {
                db.connection()
                    .query_row(
                        "SELECT COUNT(*) FROM executions WHERE state = 'queued'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap()
            })
            .await
            .unwrap()
    }

    /// Waits, for a bounded number of polls, until a run reaches `wanted`.
    async fn wait_for_state(worker: &Worker, run: &str, wanted: &str) {
        for _ in 0..500 {
            if state_of(worker, run).await == wanted {
                return;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the run did not reach {wanted}");
    }

    async fn state_of_run(worker: &Worker) -> String {
        worker
            .run(|db| {
                db.connection()
                    .query_row("SELECT state FROM executions", [], |row| row.get(0))
                    .unwrap()
            })
            .await
            .unwrap()
    }

    fn not_stopped() -> (watch::Sender<bool>, watch::Receiver<bool>) {
        watch::channel(false)
    }

    #[tokio::test]
    async fn a_claimed_prompt_runs_with_its_arguments_and_its_reply_is_settled() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        let run = claim(&worker).await;
        let (_stop, stopping) = not_stopped();

        let ending = execute(&worker, &fake_claude(), Profile::Edit, &run, stopping).await;
        let Ending::Completed(reply) = &ending else {
            panic!("expected a completed run");
        };
        assert!(reply.as_str().contains(&format!("--session-id {NATIVE}")));
        assert!(
            reply
                .as_str()
                .contains("--allowedTools Read,Glob,Grep,Write,Edit")
        );

        settle(&worker, run.id, &ending).await.unwrap();
        assert_eq!(state_of_run(&worker).await, "completed");
    }

    #[tokio::test]
    async fn a_resumed_session_is_resumed_not_created_again() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        worker
            .run(|db| {
                db.connection()
                    .execute("UPDATE sessions SET native_started = 1", [])
                    .unwrap()
            })
            .await
            .unwrap();
        let run = claim(&worker).await;
        let (_stop, stopping) = not_stopped();

        let ending = execute(&worker, &fake_claude(), Profile::ReadOnly, &run, stopping).await;
        let Ending::Completed(reply) = &ending else {
            panic!("expected a completed run");
        };
        assert!(reply.as_str().contains(&format!("--resume {NATIVE}")));
        assert!(!reply.as_str().contains("--session-id"));
    }

    #[tokio::test]
    async fn output_that_cannot_be_read_is_uncertain_and_not_completed() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        let run = claim(&worker).await;
        let (_stop, stopping) = not_stopped();

        // `echo` exits cleanly but prints the arguments, which are not a result.
        let ending = execute(
            &worker,
            Path::new("/bin/echo"),
            Profile::Edit,
            &run,
            stopping,
        )
        .await;
        assert!(matches!(
            ending,
            Ending::Uncertain {
                reason: "malformed_output",
                ..
            }
        ));
        settle(&worker, run.id, &ending).await.unwrap();
        assert_eq!(state_of_run(&worker).await, "uncertain");
    }

    #[tokio::test]
    async fn a_missing_executable_fails_the_run_without_a_result() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        let run = claim(&worker).await;
        let (_stop, stopping) = not_stopped();

        let missing = dir.path().join("no-such-claude");
        let ending = execute(&worker, &missing, Profile::Edit, &run, stopping).await;
        assert!(matches!(
            ending,
            Ending::Failed {
                reason: "not_started",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_run_stopped_before_it_starts_is_cancelled_without_starting_a_process() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        let run = claim(&worker).await;
        let (stop, stopping) = not_stopped();
        stop.send(true).unwrap();

        let ending = execute(&worker, &fake_claude(), Profile::Edit, &run, stopping).await;
        assert!(matches!(
            ending,
            Ending::Cancelled {
                reason: "cancelled",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_run_whose_directory_is_gone_is_refused_before_it_starts() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("removed");
        let (_root, worker) = queued(&gone);
        let run = claim(&worker).await;
        let (_stop, stopping) = not_stopped();

        let ending = execute(&worker, &fake_claude(), Profile::Edit, &run, stopping).await;
        assert!(matches!(
            ending,
            Ending::Failed {
                reason: "directory_unavailable",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_directory_recorded_through_a_symlink_is_refused() {
        // The recorded path no longer resolves to itself, so the run is not started.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (_root, worker) = queued(&link);
        let run = claim(&worker).await;
        let (_stop, stopping) = not_stopped();

        let ending = execute(&worker, &fake_claude(), Profile::Edit, &run, stopping).await;
        assert!(matches!(
            ending,
            Ending::Failed {
                reason: "directory_moved",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_run_whose_project_is_disabled_after_its_claim_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        let run = claim(&worker).await;
        worker
            .run(|db| {
                db.connection()
                    .execute("UPDATE projects SET enabled = 0", [])
                    .unwrap()
            })
            .await
            .unwrap();
        let (_stop, stopping) = not_stopped();

        let ending = execute(&worker, &fake_claude(), Profile::Edit, &run, stopping).await;
        assert!(matches!(
            ending,
            Ending::Failed {
                reason: "not_authorized",
                ..
            }
        ));
    }

    /// Waits for the next run to end and settles it, as the scheduler does.
    async fn finish_next(scheduler: &mut Scheduler) {
        if let Some(joined) = scheduler.runs.join_next_with_id().await {
            scheduler.record(joined).await;
        }
    }

    /// A scheduler over `worker` that has not started. Its binary is the fake.
    fn scheduler_over(worker: Worker, concurrency: usize) -> Scheduler {
        let (_stop, stopping) = not_stopped();
        let settings = Settings {
            binary: fake_claude(),
            profile: Profile::Edit,
            concurrency,
        };
        Scheduler::new(Arc::new(worker), settings, stopping)
    }

    #[tokio::test]
    async fn a_busy_native_session_keeps_its_prompt_queued() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("listing.json"),
            format!(r#"[{{"sessionId":"{NATIVE}","status":"busy"}}]"#),
        )
        .unwrap();
        let (_root, worker) = queued(dir.path());
        let mut scheduler = scheduler_over(worker, 4);

        scheduler.start_runs().await;

        assert!(scheduler.runs.is_empty());
        assert_eq!(state_of_run(&scheduler.database).await, "queued");
    }

    #[tokio::test]
    async fn a_listing_that_cannot_be_read_keeps_the_prompt_queued() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("listing.json"), "not json").unwrap();
        let (_root, worker) = queued(dir.path());
        let mut scheduler = scheduler_over(worker, 4);

        scheduler.start_runs().await;

        assert!(scheduler.runs.is_empty());
        assert_eq!(state_of_run(&scheduler.database).await, "queued");
    }

    #[tokio::test]
    async fn a_free_session_is_claimed_and_its_run_completes() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        let mut scheduler = scheduler_over(worker, 4);

        scheduler.start_runs().await;
        finish_next(&mut scheduler).await;

        assert_eq!(state_of_run(&scheduler.database).await, "completed");
    }

    #[tokio::test]
    async fn the_concurrency_limit_holds_back_a_second_session() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        add_session(&worker, dir.path(), SESSION_TWO, NATIVE_TWO).await;
        add_prompt(&worker, SESSION_TWO, RUN_TWO, "nonce-2").await;
        let mut scheduler = scheduler_over(worker, 1);

        scheduler.start_runs().await;

        assert_eq!(scheduler.runs.len(), 1);
        assert_eq!(queued_count(&scheduler.database).await, 1);
        finish_next(&mut scheduler).await;
    }

    #[tokio::test]
    async fn one_session_runs_its_prompts_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        add_prompt(&worker, SESSION, RUN_TWO, "nonce-2").await;
        let mut scheduler = scheduler_over(worker, 4);

        scheduler.start_runs().await;
        finish_next(&mut scheduler).await;
        assert_eq!(state_of(&scheduler.database, RUN).await, "completed");
        assert_eq!(state_of(&scheduler.database, RUN_TWO).await, "queued");

        scheduler.start_runs().await;
        finish_next(&mut scheduler).await;
        assert_eq!(state_of(&scheduler.database, RUN_TWO).await, "completed");
    }

    #[tokio::test]
    async fn a_cancel_request_stops_a_running_execution_and_settles_it_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        // The fake claude then sleeps, so the run is still going when it is cancelled.
        std::fs::write(dir.path().join("block"), "").unwrap();
        let (_root, worker) = queued(dir.path());
        let mut scheduler = scheduler_over(worker, 4);
        scheduler.start_runs().await;
        wait_for_state(&scheduler.database, RUN, "running").await;

        let id: ExecutionId = RUN.parse().unwrap();
        scheduler
            .database
            .run(move |db| db.request_cancel(&id))
            .await
            .unwrap()
            .unwrap();
        scheduler.request_cancels().await;
        finish_next(&mut scheduler).await;

        assert_eq!(state_of(&scheduler.database, RUN).await, "cancelled");
    }

    #[test]
    fn recovery_stops_marked_survivors_and_leaves_an_unmarked_process_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, mut db) = seeded(dir.path());
        let run = match db.claim_next_execution(&session(), NOW).unwrap() {
            ClaimOutcome::Claimed(run) => run,
            other => panic!("expected a claim, got {other:?}"),
        };

        // The recorded process is unmarked, so it must survive recovery.
        let mut unmarked = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let recorded = process::identity(unmarked.id()).unwrap();
        db.mark_running(
            &run.id,
            &ProcessIdentity {
                pid: recorded.pid,
                start_ticks: recorded.start_ticks,
                boot_id: recorded.boot_id.clone(),
            },
        )
        .unwrap();
        // A marked process with no recorded identity must be stopped.
        let mut marked = Command::new("sleep")
            .arg("30")
            .env(EXECUTION_NONCE_ENV, &run.nonce)
            .spawn()
            .unwrap();

        recover_interrupted_runs(&mut db).unwrap();

        let status = marked.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(unmarked.try_wait().unwrap().is_none());
        unmarked.kill().unwrap();
        unmarked.wait().unwrap();
    }

    #[tokio::test]
    async fn an_invalid_native_session_id_is_refused_and_claude_is_not_launched() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        worker
            .run(|db| {
                db.connection()
                    .execute("UPDATE sessions SET native_session_id = 'not-a-uuid'", [])
                    .unwrap()
            })
            .await
            .unwrap();
        let run = claim(&worker).await;
        // A stand-in that leaves a file behind if it is ever started.
        let launched = dir.path().join("launched");
        let probe = dir.path().join("claude-probe");
        std::fs::write(
            &probe,
            format!("#!/bin/sh\ntouch '{}'\n", launched.display()),
        )
        .unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_stop, stopping) = not_stopped();

        let ending = execute(&worker, &probe, Profile::Edit, &run, stopping).await;

        assert!(matches!(
            ending,
            Ending::Failed {
                reason: "native_session_invalid",
                ..
            }
        ));
        assert!(!launched.exists(), "Claude Code must not be started");
    }

    #[tokio::test]
    async fn an_outcome_for_a_run_already_finished_is_dropped_and_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        let run = claim(&worker).await;
        // Cancelled is final, so no completion can be recorded for this run.
        worker
            .run(|db| {
                db.connection()
                    .execute(
                        "UPDATE executions SET state = 'cancelled', finished_ms = 1",
                        [],
                    )
                    .unwrap()
            })
            .await
            .unwrap();
        let scheduler = scheduler_over(worker, 4);
        let reply = Markdown::new("would be a second answer").unwrap();

        let kept = settle_outcome(&scheduler.database, run.id, Ending::Completed(reply)).await;

        assert!(kept.is_none(), "a final run has nothing left to record");
        assert_eq!(state_of_run(&scheduler.database).await, "cancelled");
        assert_eq!(
            count_outbox(&scheduler.database, "would be a second answer").await,
            0,
            "no reply is queued for it"
        );
    }

    #[tokio::test]
    async fn a_refused_settlement_is_kept_and_recorded_once_the_database_accepts_it() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, worker) = queued(dir.path());
        let run = claim(&worker).await;
        // Every change of state is refused while the trigger exists.
        worker
            .run(move |db| {
                db.connection()
                    .execute("UPDATE executions SET state = 'running', child_pid = 123, child_start_ticks = 1, boot_id = 'test-boot' WHERE id = ?1", [run.id.to_string()])
                    .unwrap();
                db.connection()
                    .execute_batch(
                        "CREATE TRIGGER refuse_settle BEFORE UPDATE OF state ON executions
                         BEGIN SELECT RAISE(ABORT, 'refused'); END;",
                    )
                    .unwrap()
            })
            .await
            .unwrap();
        let scheduler = scheduler_over(worker, 4);
        let reply = Markdown::new("the answer").unwrap();

        let kept = settle_outcome(&scheduler.database, run.id, Ending::Completed(reply))
            .await
            .expect("the outcome is kept, not dropped");
        assert_eq!(state_of_run(&scheduler.database).await, "running");

        // Once the database accepts the write, the same outcome is recorded once.
        scheduler
            .database
            .run(|db| {
                db.connection()
                    .execute_batch("DROP TRIGGER refuse_settle")
                    .unwrap()
            })
            .await
            .unwrap();
        let mut scheduler = scheduler;
        scheduler.keep(run.id, kept);
        scheduler.retry_unsettled().await;

        assert!(scheduler.unsettled.is_empty());
        assert_eq!(state_of_run(&scheduler.database).await, "completed");
        assert_eq!(count_outbox(&scheduler.database, "the answer").await, 1);
    }

    async fn count_outbox(worker: &Worker, text: &str) -> i64 {
        let pattern = format!("{text}%");
        worker
            .run(move |db| {
                db.connection()
                    .query_row(
                        "SELECT count(*) FROM outbox WHERE content LIKE ?1",
                        [pattern],
                        |row| row.get(0),
                    )
                    .unwrap()
            })
            .await
            .unwrap()
    }

    #[test]
    fn a_run_whose_processes_were_not_confirmed_stopped_is_uncertain() {
        let native = NativeSessionId::new(NATIVE).unwrap();
        let finished = Finished {
            exit: Exit::Success,
            stdout: Vec::new(),
            stdout_incomplete: false,
            stderr: Vec::new(),
            stop: None,
            contained: false,
        };
        assert!(matches!(
            ending_for(&finished, &native),
            Ending::Uncertain {
                reason: "containment_failed",
                ..
            }
        ));
    }

    #[test]
    fn refused_tool_calls_are_stated_before_the_reply() {
        let native = NativeSessionId::new(NATIVE).unwrap();
        let body = format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"session_id":"{NATIVE}","result":"Could not write","permission_denials":[{{"tool_name":"Write"}},{{"tool_name":"Edit"}}]}}"#
        );
        let finished = Finished {
            exit: Exit::Success,
            stdout: body.into_bytes(),
            stdout_incomplete: false,
            stderr: Vec::new(),
            stop: None,
            contained: true,
        };
        let Ending::Failed {
            reason: "permission_denied",
            reply: Some(reply),
        } = ending_for(&finished, &native)
        else {
            panic!("expected a permission-denied failure");
        };
        assert!(reply.as_str().contains("denied 2 tool call(s)"));
        assert!(reply.as_str().ends_with("Could not write"));
    }
}
