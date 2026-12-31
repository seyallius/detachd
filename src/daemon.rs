//! The foreground daemon: single-instance enforcement, the IPC socket and
//! graceful shutdown.

use std::{
    fs::{self, File, OpenOptions, Permissions, TryLockError},
    future::Future,
    io,
    os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

use crate::{
    adapters::{
        persistence::{Database, DatabaseError, Worker},
        telegram::{TelegramProvider, credentials::load_bot_token, settings::TelegramSettings},
    },
    config::Config,
    domain::ConversationId,
    inbound::Poller,
    ipc::{self, Command, PROTOCOL_VERSION, ProtocolError, Reply, Request, Response},
    outbox::{self, ConnectFailure, Delivery, Observer, SenderState, Timing},
    paths::{Paths, PathsError, create_private_dir, own_uid},
    projects::{self, Directories},
    scheduler,
    sessions,
};

/// Process exit code for "another daemon is running". The service unit does not
/// restart on it.
pub const ALREADY_RUNNING_EXIT: u8 = 75;

const MAX_CONNECTIONS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an in-flight notification may finish after shutdown starts. Past this,
/// it is abandoned and recovered as possibly ambiguous on the next start.
const DELIVERY_GRACE: Duration = Duration::from_secs(10);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// Large requests (above `ipc::MAX_FRAME`) that may be read at once. Each can hold
/// up to `ipc::MAX_REQUEST_FRAME` bytes while it is read and decoded, so this
/// bounds that memory. See the estimate in `docs/ARCHITECTURE.md`.
const MAX_LARGE_REQUESTS: usize = 2;
/// How long a large request waits for a permit before it is refused as busy. The
/// wait is inside the connection's `IO_TIMEOUT`, so it must end first: a busy reply
/// is written only if the header arrived promptly and the wait ran out in time.
/// A client that sends its header slowly, or stalls, gets no reply at all.
const LARGE_WAIT: Duration = Duration::from_secs(1);
const _: () = assert!(LARGE_WAIT.as_nanos() < IO_TIMEOUT.as_nanos());

/// Failure to start or run the daemon.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error(
        "refusing to run the detachd daemon as root; run this as your normal user, without sudo"
    )]
    Root,
    #[error("another detachd daemon is already running; see `detachd status`")]
    AlreadyRunning,
    #[error(transparent)]
    Paths(#[from] PathsError),
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error("{} exists and is not a socket; move it away and retry", .0.display())]
    NotASocket(PathBuf),
    #[error("cannot {action} {}", .path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    #[error("cannot start the async runtime or signal handlers")]
    Runtime(#[source] io::Error),
    #[error("cannot become a child subreaper, so run processes cannot be contained")]
    Subreaper(#[source] io::Error),
    #[error("cannot start the database thread")]
    DatabaseThread(#[source] io::Error),
    #[error("cannot recover the notification queue: {0}")]
    Queue(String),
    #[error("the configuration cannot be used: {0}")]
    Configuration(String),
}

fn io_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> DaemonError {
    let path = path.to_owned();
    move |source| DaemonError::Io {
        action,
        path,
        source,
    }
}

/// Fails if this process runs as root: the agents the daemon drives would
/// inherit that. There is deliberately no override.
pub fn ensure_unprivileged() -> Result<(), DaemonError> {
    refuse_root(current_uid()?)
}

fn current_uid() -> Result<u32, DaemonError> {
    own_uid().map_err(io_error("inspect", Path::new("/proc/self")))
}

fn refuse_root(uid: u32) -> Result<(), DaemonError> {
    if uid == 0 {
        return Err(DaemonError::Root);
    }
    Ok(())
}

/// Runs the daemon until SIGTERM, SIGINT or a stop request. Refuses root before
/// touching anything. With `telegram` settings, also sends queued notifications.
pub fn run(paths: &Paths, telegram: Option<&TelegramSettings>) -> Result<(), DaemonError> {
    run_as(current_uid()?, paths, telegram)
}

/// [`run`] with the user id injected, so that refusing root can be tested.
fn run_as(uid: u32, paths: &Paths, telegram: Option<&TelegramSettings>) -> Result<(), DaemonError> {
    refuse_root(uid)?;
    block_on_then_abandon(async {
        // Before binding, so a signal can never kill a daemon that owns a socket.
        let mut terminate = signal(SignalKind::terminate()).map_err(DaemonError::Runtime)?;
        let mut interrupt = signal(SignalKind::interrupt()).map_err(DaemonError::Runtime)?;
        let shutdown = async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        };
        run_daemon(paths, telegram, shutdown).await
    })?
}

/// Binds, starts delivery when it is configured, and serves until `shutdown`.
/// Split from `run_as` so that tests can drive the same wiring with their own
/// shutdown signal.
async fn run_daemon(
    paths: &Paths,
    telegram: Option<&TelegramSettings>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), DaemonError> {
    // Before anything is started, so every descendant of a run is adopted here.
    crate::adapters::process::become_subreaper().map_err(DaemonError::Subreaper)?;
    // Read before binding, so a bad file stops the daemon without leaving a socket.
    let execution = scheduler_settings(
        &Config::load(&paths.config_file())
            .map_err(|error| DaemonError::Configuration(error.to_string()))?
            .execution,
    )?;
    let daemon = Daemon::bind(paths, telegram)?;
    let delivery = telegram.map(|settings| {
        start_telegram(
            settings,
            &paths.telegram_token_file(),
            Arc::clone(&daemon.context.database),
        )
    });
    if let Some(delivery) = &delivery {
        // Set once, before serving, so status can read the sender. A second set
        // is impossible here, so its refusal carries no information.
        let _ = daemon.context.sender.set(delivery.observer());
    }
    // One poller per daemon, and a daemon holds the instance locks, so one poller
    // runs per configured provider instance.
    let poller = telegram.map(|settings| {
        start_inbound(
            settings,
            &paths.telegram_token_file(),
            Arc::clone(&daemon.context.database),
        )
    });
    let scheduler = scheduler::spawn(Arc::clone(&daemon.context.database), execution);
    daemon.serve(shutdown, delivery, poller, scheduler).await;
    Ok(())
}

/// The scheduler's settings from the `[execution]` table. A configured executable
/// must be absolute, so that the daemon never resolves `claude` through a directory
/// the owner did not name.
fn scheduler_settings(
    execution: &crate::config::ExecutionConfig,
) -> Result<scheduler::Settings, DaemonError> {
    let binary = match &execution.claude {
        Some(path) if !path.is_absolute() => {
            return Err(DaemonError::Configuration(
                "execution.claude must be an absolute path".to_owned(),
            ));
        }
        Some(path) => path.clone(),
        None => PathBuf::from("claude"),
    };
    Ok(scheduler::Settings {
        binary,
        profile: execution.profile,
        concurrency: execution.concurrency.get(),
    })
}

/// Starts polling for the owner's messages on the configured bot. It connects and
/// verifies the destination the same way delivery does, and it re-reads the token
/// on every attempt.
fn start_inbound(settings: &TelegramSettings, token_file: &Path, database: Arc<Worker>) -> Poller {
    let settings = settings.clone();
    let token_file = token_file.to_path_buf();
    Poller::spawn(
        move || connect_telegram(settings.clone(), token_file.clone()),
        database,
        Timing::DEFAULT,
    )
}

/// Starts sending queued notifications to the configured bot. Nothing is sent until
/// a connection attempt verifies the bot and chat. Each attempt re-reads the token
/// file, and failed attempts are retried with backoff, so the queue is kept and the
/// daemon keeps serving.
fn start_telegram(
    settings: &TelegramSettings,
    token_file: &Path,
    database: Arc<Worker>,
) -> Delivery {
    let settings = settings.clone();
    let token_file = token_file.to_path_buf();
    Delivery::spawn(
        move || connect_telegram(settings.clone(), token_file.clone()),
        database,
        Timing::DEFAULT,
    )
}

/// One connection attempt. Its error text is logged, so it names what failed and
/// never contains the token.
async fn connect_telegram(
    settings: TelegramSettings,
    token_file: PathBuf,
) -> Result<(TelegramProvider, ConversationId), ConnectFailure> {
    let token = load_bot_token(&token_file).map_err(|error| {
        ConnectFailure::Credentials(format!("the bot token cannot be read: {error}"))
    })?;
    let provider = TelegramProvider::connect(&settings, token)
        .await
        .map_err(|error| ConnectFailure::Unverified {
            detail: format!("the bot or chat could not be verified: {error}"),
            status: error.status_reason(),
        })?;
    let conversation = provider.conversation().clone();
    Ok((provider, conversation))
}

/// Runs `future` on a single-threaded runtime, then leaves without waiting for
/// work still on the blocking pool. Dropping a runtime waits for that work, for
/// ever if it is stuck in the kernel. Only reads may be put there.
fn block_on_then_abandon<T>(future: impl Future<Output = T>) -> Result<T, DaemonError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(DaemonError::Runtime)?;
    let output = runtime.block_on(future);
    runtime.shutdown_background();
    Ok(output)
}

/// The wire form of the sender's state. Every reason is a fixed text.
fn wire_state(state: &SenderState) -> ipc::DeliveryState {
    match state {
        SenderState::Connecting { attempts, reason } => ipc::DeliveryState::Connecting {
            attempts: *attempts,
            reason: reason.clone(),
        },
        SenderState::CredentialsUnavailable => ipc::DeliveryState::CredentialsUnavailable,
        SenderState::Ready => ipc::DeliveryState::Ready,
        SenderState::Backoff { failures } => ipc::DeliveryState::Backoff {
            failures: *failures,
        },
        SenderState::Paused => ipc::DeliveryState::Paused,
        SenderState::Failed { reason } => ipc::DeliveryState::Failed {
            reason: (*reason).to_owned(),
        },
    }
}

/// A daemon that owns its socket but is not yet serving.
struct Daemon {
    listener: UnixListener,
    socket: PathBuf,
    context: Arc<Context>,
    io_timeout: Duration,
    drain_timeout: Duration,
    // Declared last and released last: held until the socket has been removed.
    _locks: [File; 2],
}

/// What connection handlers share.
struct Context {
    uid: u32,
    started: Instant,
    schema_version: i64,
    data_dir: String,
    /// Closes the database when the last reference goes, before the locks do. The
    /// notification sender holds a reference too, and is finished before serving ends.
    database: Arc<Worker>,
    directories: Directories,
    large: Arc<Semaphore>,
    /// The configured messaging, if any, and the token file that completes a
    /// destination. Read per completion, so a rotated token takes effect.
    telegram: Option<TelegramSettings>,
    token_file: PathBuf,
    /// The sender's published state, for status. Unset when no destination is
    /// configured, and set once when delivery starts.
    sender: OnceLock<Observer>,
}

impl Daemon {
    /// Takes the instance locks, opens the database and binds the socket. Must
    /// be called inside a Tokio runtime.
    fn bind(paths: &Paths, telegram: Option<&TelegramSettings>) -> Result<Self, DaemonError> {
        let socket = paths.socket_file()?;
        let runtime_dir = paths.runtime_dir()?;
        create_private_dir(runtime_dir).map_err(io_error("create", runtime_dir))?;
        paths
            .create_data_dir()
            .map_err(io_error("create", paths.data_dir()))?;
        // One lock per shared resource: the socket and the database. Distinct
        // names, because both directories may be the same.
        let locks = [
            lock(&runtime_dir.join("socket.lock"))?,
            lock(&paths.data_dir().join("database.lock"))?,
        ];
        // The process's own identity, not the runtime directory's owner.
        let uid = current_uid()?;

        let mut database = Database::open(&paths.database_file())?;
        let schema_version = database.schema_version()?;
        // Recovery is safe only under the instance locks taken above. It must not move
        // into `Database::open`, which `detachd init` also calls without them.
        let interrupted = database
            .reclaim_in_flight()
            .map_err(|error| DaemonError::Queue(error.to_string()))?;
        if interrupted > 0 {
            tracing::warn!(
                count = interrupted,
                "notifications were interrupted while sending; they will be sent again and may arrive twice"
            );
        }
        // Runs a previous daemon left behind are stopped and settled here, before any
        // scheduler starts, so none can still be in progress.
        let recovered = scheduler::recover_interrupted_runs(&mut database)
            .map_err(|error| DaemonError::Queue(error.to_string()))?;
        if recovered > 0 {
            tracing::warn!(
                count = recovered,
                "executions were interrupted; they are uncertain and will not run again"
            );
        }
        let database = Arc::new(Worker::spawn(database).map_err(DaemonError::DatabaseThread)?);

        remove_stale_socket(&socket)?;
        let listener = UnixListener::bind(&socket).map_err(io_error("bind", &socket))?;
        // The 0700 directory protects the socket until this takes effect.
        fs::set_permissions(&socket, Permissions::from_mode(0o600))
            .map_err(io_error("restrict", &socket))?;

        Ok(Self {
            listener,
            socket,
            context: Arc::new(Context {
                uid,
                started: Instant::now(),
                schema_version,
                data_dir: paths.data_dir().display().to_string(),
                database,
                directories: Directories::default(),
                large: Arc::new(Semaphore::new(MAX_LARGE_REQUESTS)),
                telegram: telegram.cloned(),
                token_file: paths.telegram_token_file(),
                sender: OnceLock::new(),
            }),
            io_timeout: IO_TIMEOUT,
            drain_timeout: DRAIN_TIMEOUT,
            _locks: locks,
        })
    }

    /// Serves until `shutdown` resolves or a client asks to stop, then gives
    /// in-flight connections a bounded time to finish.
    async fn serve(
        self,
        shutdown: impl Future<Output = ()>,
        delivery: Option<Delivery>,
        poller: Option<Poller>,
        scheduler: scheduler::Handle,
    ) {
        tracing::info!(socket = %self.socket.display(), "daemon listening");
        // Each task returns whether its client asked the daemon to stop.
        let mut tasks = JoinSet::new();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                Some(finished) = tasks.join_next() => match finished {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(error) => tracing::error!(%error, "connection task failed"),
                },
                accepted = self.listener.accept(), if tasks.len() < MAX_CONNECTIONS => {
                    match accepted {
                        Ok((stream, _)) => {
                            let context = Arc::clone(&self.context);
                            tasks.spawn(handle(stream, context, self.io_timeout));
                        }
                        Err(error) => {
                            // E.g. out of file descriptors: do not spin.
                            tracing::warn!(%error, "cannot accept a connection");
                            tokio::time::sleep(ACCEPT_BACKOFF).await;
                        }
                    }
                }
            }
        }
        tracing::info!("daemon shutting down");
        if let Some(poller) = &poller {
            // Fetch nothing new while connections drain.
            poller.request_stop();
        }
        // Both are bounded, so they run together: the stop waits for the longer one.
        // Both finish before `self` is dropped, so the database closes only afterwards.
        let drain = async {
            let drained = tokio::time::timeout(self.drain_timeout, async {
                while tasks.join_next().await.is_some() {}
            })
            .await;
            if drained.is_err() {
                tracing::warn!("abandoning connections that did not finish in time");
                tasks.shutdown().await;
            }
        };
        // Runs settle before delivery stops, so their replies can still be sent.
        let finish_delivery = async move {
            scheduler.finish(scheduler::SHUTDOWN_GRACE).await;
            if let Some(delivery) = delivery {
                delivery.request_stop();
                delivery.finish(DELIVERY_GRACE).await;
            }
        };
        let finish_poller = async {
            if let Some(poller) = poller {
                poller.finish(DELIVERY_GRACE).await;
            }
        };
        tokio::join!(drain, finish_delivery, finish_poller);
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.socket) {
            tracing::warn!(%error, "cannot remove the socket");
        }
    }
}

/// Takes an exclusive advisory lock, released by the kernel when the process
/// exits however it exits. The file is never deleted: that would let two
/// processes lock different files of the same name.
fn lock(path: &Path) -> Result<File, DaemonError> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .map_err(io_error("open", path))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(DaemonError::AlreadyRunning),
        Err(TryLockError::Error(source)) => Err(io_error("lock", path)(source)),
    }
}

/// Removes a socket left behind by a crashed daemon. Anything that is not a
/// dead socket is left alone.
fn remove_stale_socket(socket: &Path) -> Result<(), DaemonError> {
    match fs::symlink_metadata(socket) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error("inspect", socket)(err)),
        Ok(meta) if !meta.file_type().is_socket() => {
            return Err(DaemonError::NotASocket(socket.to_owned()));
        }
        Ok(_) => {}
    }
    match std::os::unix::net::UnixStream::connect(socket) {
        Ok(_) => Err(DaemonError::AlreadyRunning),
        Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
            tracing::info!("removing the socket left by a previous daemon");
            fs::remove_file(socket).map_err(io_error("remove", socket))
        }
        Err(err) => Err(io_error("probe", socket)(err)),
    }
}

/// Serves one connection. Returns true if the client asked the daemon to stop.
async fn handle(mut stream: UnixStream, context: Arc<Context>, io_timeout: Duration) -> bool {
    match stream.peer_cred() {
        Ok(peer) if peer.uid() == context.uid => {}
        Ok(peer) => {
            tracing::warn!(uid = peer.uid(), "rejected a connection from another user");
            return false;
        }
        Err(error) => {
            tracing::warn!(%error, "cannot identify a client");
            return false;
        }
    }
    match tokio::time::timeout(io_timeout, exchange(&mut stream, &context)).await {
        Ok(Ok(stop)) => stop,
        Ok(Err(error)) => {
            tracing::debug!(%error, "connection failed");
            false
        }
        Err(_) => {
            tracing::debug!("connection timed out");
            false
        }
    }
}

async fn exchange(stream: &mut UnixStream, context: &Context) -> io::Result<bool> {
    let header = stream.read_u32().await?;
    let len = match ipc::request_len(header) {
        Ok(len) => len,
        // The body is not read, so the client is refused without sending it.
        Err(error) => return answer(stream, Err(error), context, None).await,
    };
    // A large request takes its permit before reading any of its body, and keeps it
    // until it is answered. A stalled body holds the permit only until the
    // connection's I/O timeout ends the handler, which drops it.
    let permit = if len > ipc::MAX_FRAME {
        match acquire_large(context).await {
            Some(permit) => Some(permit),
            None => {
                let busy = "the daemon is busy with other large requests; try again";
                write_reply(stream, Reply::Error(busy.to_owned())).await?;
                // Drain the body into nothing before closing. Closing with it unread
                // can reset the connection before the client reads the reply.
                let mut body = AsyncReadExt::take(&mut *stream, len as u64);
                tokio::io::copy(&mut body, &mut tokio::io::sink()).await?;
                return Ok(false);
            }
        }
    } else {
        None
    };
    let mut payload = Vec::new();
    let read = AsyncReadExt::take(&mut *stream, len as u64)
        .read_to_end(&mut payload)
        .await?;
    if read != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let request = ipc::decode::<Request>(&payload);
    drop(payload);
    answer(stream, request, context, permit).await
}

/// Waits a bounded time for one of the large-request permits.
async fn acquire_large(context: &Context) -> Option<OwnedSemaphorePermit> {
    tokio::time::timeout(LARGE_WAIT, Arc::clone(&context.large).acquire_owned())
        .await
        .ok()?
        .ok()
}

/// Runs a request and sends its reply. `permit` travels with the request: a
/// completion hands it to the database job, which releases it when the job ends.
async fn answer(
    stream: &mut UnixStream,
    request: Result<Request, ProtocolError>,
    context: &Context,
    permit: Option<OwnedSemaphorePermit>,
) -> io::Result<bool> {
    let (reply, stop) = respond(request, context, permit).await;
    let frame = response_frame(reply).map_err(io::Error::other)?;
    let written = stream.write_all(&frame).await;
    // An accepted stop request stands even if the client has already gone.
    if stop {
        return Ok(true);
    }
    written.map(|()| false)
}

async fn write_reply(stream: &mut UnixStream, reply: Reply) -> io::Result<()> {
    let frame = response_frame(reply).map_err(io::Error::other)?;
    stream.write_all(&frame).await
}

/// Encodes a reply. One too large to send is replaced by an explanation, so the
/// client is never left with a silently closed connection.
fn response_frame(reply: Reply) -> Result<Vec<u8>, ProtocolError> {
    let encode = |reply| {
        ipc::encode(&Response {
            version: PROTOCOL_VERSION,
            reply,
        })
    };
    match encode(reply) {
        // shortcut: one frame holds a few hundred projects; page `list` if
        // anyone ever registers that many.
        Err(ProtocolError::Length(len)) => encode(Reply::Error(format!(
            "the reply ({len} bytes) is too large to send"
        ))),
        encoded => encoded,
    }
}

async fn respond(
    request: Result<Request, ProtocolError>,
    context: &Context,
    permit: Option<OwnedSemaphorePermit>,
) -> (Reply, bool) {
    match request.map(|request| request.command) {
        Ok(Command::Status) => {
            // Each read is bounded, so a busy database leaves the rest of status intact.
            let (state, destination) = match context.sender.get() {
                Some(observer) => {
                    let published = observer.published();
                    (wire_state(&published.state), published.destination)
                }
                None => (ipc::DeliveryState::Unconfigured, None),
            };
            let queue = outbox::queue_counts(&context.database, destination)
                .await
                .map(|stats| ipc::QueueStatus {
                    pending: stats.active,
                    held: stats.held,
                    failed: stats.failed,
                });
            let status = ipc::Status {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                uptime_secs: context.started.elapsed().as_secs(),
                schema_version: context.schema_version,
                data_dir: context.data_dir.clone(),
                notifications: outbox::notifications_enabled(&context.database).await,
                delivery: Some(ipc::DeliveryStatus { state, queue }),
            };
            (Reply::Status(status), false)
        }
        Ok(Command::Stop) => (Reply::Stopping, true),
        Ok(Command::Project(request)) => {
            let reply = projects::handle(&context.database, &context.directories, request).await;
            (reply, false)
        }
        Ok(Command::TurnCompleted(turn)) => {
            let reply = sessions::record(&context.database, &context.directories, turn).await;
            (reply, false)
        }
        Ok(Command::Sessions) => (sessions::list(&context.database).await, false),
        Ok(Command::Capabilities) => (
            Reply::Capabilities(ipc::Capabilities { completions: true }),
            false,
        ),
        Ok(Command::SetNotifications { enabled }) => (
            projects::set_notifications(&context.database, enabled).await,
            false,
        ),
        Ok(Command::SetProjectNotifications { name, enabled }) => (
            projects::set_project_notifications(&context.database, name, enabled).await,
            false,
        ),
        Ok(Command::Completion(completion)) => {
            let messaging = sessions::Messaging {
                settings: context.telegram.as_ref(),
                token_file: &context.token_file,
            };
            let reply = sessions::complete(
                &context.database,
                &context.directories,
                messaging,
                completion,
                permit,
            )
            .await;
            (reply, false)
        }
        Err(error) => {
            tracing::debug!(%error, "rejected a request");
            (Reply::Error(error.to_string()), false)
        }
    }
}

#[cfg(test)]
mod telegram_delivery;

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream as ClientStream;
    use std::thread::JoinHandle;
    use std::{
        ffi::OsString,
        io::{Read, Write},
    };

    use tokio::sync::oneshot;

    use super::*;
    use crate::{
        adapters::persistence::{Claim, NewNotification},
        domain::{
            AbsolutePath, AgentKind, ConversationId, NativeSession, NativeSessionId,
            NotificationId, Project, ProjectId, ProjectName, ProviderInstanceId, Session,
            SessionId,
        },
        ipc::{
            CallError, CompletedTurn, Completion, CompletionReport, NotificationOutcome,
            ProjectRequest, ReplyText, SkipReason,
        },
        messaging::Markdown,
    };

    const WAIT: Duration = Duration::from_secs(5);

    fn paths_in(dir: &Path) -> Paths {
        let base = OsString::from(dir);
        Paths::resolve(|name| name.starts_with("XDG_").then(|| base.clone())).unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Seeds one queued notification and claims it, as a sender would before a crash.
    fn seed_in_flight(paths: &Paths) -> NotificationId {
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
        let instance = ProviderInstanceId::new("telegram:a#1").unwrap();
        let conversation = ConversationId::new("-100").unwrap();
        let content = Markdown::new("in flight").unwrap();
        let id = db
            .enqueue(
                &NewNotification {
                    session: &session.id,
                    instance: &instance,
                    conversation: &conversation,
                    content: &content,
                },
                0,
            )
            .unwrap();
        assert!(matches!(
            db.claim_next(&instance, &conversation, 0).unwrap(),
            Claim::Due(_)
        ));
        id
    }

    /// The state and ambiguity count of one notification, read on a fresh connection.
    fn outbox_row(paths: &Paths, id: &NotificationId) -> (String, i64) {
        let db = Database::open(&paths.database_file()).unwrap();
        db.connection()
            .query_row(
                "SELECT state, ambiguous_count FROM outbox WHERE id = ?1",
                [id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    #[test]
    fn an_interrupted_send_is_requeued_by_the_next_daemon_as_possibly_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        paths.create_data_dir().unwrap();
        let id = seed_in_flight(&paths);

        block_on_then_abandon(async {
            let _daemon = Daemon::bind(&paths, None).unwrap();
        })
        .unwrap();

        assert_eq!(outbox_row(&paths, &id), ("queued".to_owned(), 1));
    }

    #[test]
    fn a_second_daemon_cannot_recover_a_send_the_first_still_owns() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        paths.create_data_dir().unwrap();
        let id = seed_in_flight(&paths);

        block_on_then_abandon(async {
            let _first = Daemon::bind(&paths, None).unwrap();
            // The first daemon's own recovery has run. Now a send is in flight again.
            let mut db = Database::open(&paths.database_file()).unwrap();
            let instance = ProviderInstanceId::new("telegram:a#1").unwrap();
            let conversation = ConversationId::new("-100").unwrap();
            assert!(matches!(
                db.claim_next(&instance, &conversation, i64::MAX).unwrap(),
                Claim::Due(_)
            ));
            assert!(Daemon::bind(&paths, None).is_err());
        })
        .unwrap();

        assert_eq!(outbox_row(&paths, &id), ("sending".to_owned(), 1));
    }

    struct Running {
        socket: PathBuf,
        shutdown: oneshot::Sender<()>,
        thread: JoinHandle<()>,
    }

    /// Serves on a separate thread, returning once the socket is bound.
    fn start(paths: &Paths, io_timeout: Duration) -> Running {
        let socket = paths.socket_file().unwrap();
        let paths = paths.clone();
        let (shutdown, stopped) = oneshot::channel::<()>();
        let (ready, is_ready) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            block_on_then_abandon(async {
                let mut daemon = Daemon::bind(&paths, None).unwrap();
                daemon.io_timeout = io_timeout;
                daemon.drain_timeout = Duration::from_millis(200);
                ready.send(()).unwrap();
                let scheduler = scheduler::spawn(
                    Arc::clone(&daemon.context.database),
                    scheduler::Settings {
                        binary: PathBuf::from("claude"),
                        profile: crate::adapters::claude::run::Profile::default(),
                        concurrency: 1,
                    },
                );
                daemon
                    .serve(
                        async {
                            let _ = stopped.await;
                        },
                        None,
                        None,
                        scheduler,
                    )
                    .await;
            })
            .unwrap();
        });
        is_ready.recv_timeout(WAIT).unwrap();
        Running {
            socket,
            shutdown,
            thread,
        }
    }

    impl Running {
        fn call(&self, command: Command) -> Result<Reply, CallError> {
            ipc::call(&self.socket, command, WAIT)
        }

        fn stop(self) {
            let _ = self.shutdown.send(());
            self.thread.join().unwrap();
        }

        /// Sends raw bytes and returns everything the daemon sends back.
        fn raw(&self, bytes: &[u8]) -> Vec<u8> {
            let mut stream = ClientStream::connect(&self.socket).unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            stream.write_all(bytes).unwrap();
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).unwrap();
            reply
        }
    }

    #[test]
    fn leaving_the_runtime_does_not_wait_for_blocked_work() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let begun = Instant::now();

        block_on_then_abandon(async {
            let (entered, is_entered) = oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let _ = entered.send(());
                // Bounded, so that a regression fails instead of hanging.
                let _ = held.recv_timeout(WAIT);
            });
            is_entered.await.unwrap();
        })
        .unwrap();

        assert!(begun.elapsed() < WAIT);
        drop(release);
    }

    /// A request above the ordinary frame limit. Its path is absolute, so the daemon
    /// reads it and answers.
    fn large_command() -> Command {
        Command::Project(ProjectRequest::Which {
            path: OsString::from(format!("/{}", "x".repeat(ipc::MAX_FRAME))),
        })
    }

    /// A connection that announces a large request and then sends nothing more.
    fn stalled_large(socket: &Path) -> ClientStream {
        let mut stream = ClientStream::connect(socket).unwrap();
        stream
            .write_all(&((ipc::MAX_FRAME + 1) as u32).to_be_bytes())
            .unwrap();
        stream
    }

    #[test]
    fn a_large_request_is_read_and_answered() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        paths.create_data_dir().unwrap();
        let running = start(&paths, IO_TIMEOUT);

        let reply = running.call(large_command());

        assert!(
            matches!(reply, Ok(Reply::Error(_) | Reply::Projects(_))),
            "{reply:?}"
        );
        running.stop();
    }

    #[test]
    fn a_large_request_is_refused_as_busy_while_every_permit_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        paths.create_data_dir().unwrap();
        let running = start(&paths, IO_TIMEOUT);
        let held: Vec<_> = (0..MAX_LARGE_REQUESTS)
            .map(|_| stalled_large(&running.socket))
            .collect();
        // The daemon takes each permit only after it accepts the stalled header, which
        // is asynchronous. Probe until it refuses one as busy, within a deadline. A
        // probe that gets a permit is answered and releases it, so probing cannot
        // disturb the state being waited for.
        let deadline = Instant::now() + WAIT;
        let reply = loop {
            let reply = running.call(large_command());
            let busy = matches!(&reply, Ok(Reply::Error(message)) if message.contains("busy"));
            if busy || Instant::now() >= deadline {
                break reply;
            }
        };

        assert!(
            matches!(&reply, Ok(Reply::Error(message)) if message.contains("busy")),
            "{reply:?}"
        );
        drop(held);
        running.stop();
    }

    #[test]
    fn a_stalled_large_request_releases_its_permit_when_its_connection_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        paths.create_data_dir().unwrap();
        let running = start(&paths, Duration::from_millis(300));
        let mut held: Vec<_> = (0..MAX_LARGE_REQUESTS)
            .map(|_| stalled_large(&running.socket))
            .collect();

        // The daemon ends each stalled connection when its I/O timeout expires, and
        // that drops the connection's permit. Reading to end of stream observes the
        // release exactly, instead of sleeping and hoping.
        for stream in &mut held {
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let mut byte = [0; 1];
            assert_eq!(
                stream.read(&mut byte).unwrap(),
                0,
                "the daemon closes a stalled connection"
            );
        }

        let reply = running.call(large_command());

        assert!(
            matches!(&reply, Ok(Reply::Error(_) | Reply::Projects(_))),
            "{reply:?}"
        );
        assert!(
            !matches!(&reply, Ok(Reply::Error(message)) if message.contains("busy")),
            "a released permit must be granted, not refused: {reply:?}"
        );
        drop(held);
        running.stop();
    }

    #[test]
    fn a_completion_is_recorded_over_the_socket_and_reports_messaging_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        paths.create_data_dir().unwrap();
        let app = dir.path().join("app");
        fs::create_dir(&app).unwrap();
        let app = app.canonicalize().unwrap();
        let running = start(&paths, IO_TIMEOUT);
        running
            .call(Command::Project(ProjectRequest::Add {
                path: app.clone().into_os_string(),
                name: None,
            }))
            .unwrap();

        let reply = running.call(Command::Completion(Completion {
            execution_nonce: None,
            turn: CompletedTurn {
                agent: "claude".to_owned(),
                session_id: "n1".to_owned(),
                start_dir: app.clone().into_os_string(),
                current_dir: app.into_os_string(),
            },
            background_tasks: 0,
            reply: ReplyText::Text {
                text: "done".to_owned(),
            },
        }));

        assert_eq!(
            reply.unwrap(),
            Reply::Completed(CompletionReport {
                recorded: true,
                notification: NotificationOutcome::Skipped(SkipReason::NotConfigured),
            })
        );
        running.stop();
    }

    #[test]
    fn a_capability_probe_is_answered_without_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        paths.create_data_dir().unwrap();
        let running = start(&paths, IO_TIMEOUT);

        let reply = running.call(Command::Capabilities);

        assert_eq!(
            reply.unwrap(),
            Reply::Capabilities(ipc::Capabilities { completions: true })
        );
        running.stop();
    }

    #[test]
    fn only_root_is_refused() {
        assert!(matches!(refuse_root(0), Err(DaemonError::Root)));
        assert!(refuse_root(1000).is_ok());
    }

    #[test]
    fn root_is_refused_before_anything_is_touched() {
        let dir = tempfile::tempdir().unwrap();
        // No XDG_RUNTIME_DIR, as under sudo: the root error must still win.
        let paths = Paths::resolve(|name| (name == "HOME").then(|| dir.path().into())).unwrap();

        assert!(matches!(run_as(0, &paths, None), Err(DaemonError::Root)));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn serves_status_on_a_private_socket_and_removes_it_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let daemon = start(&paths, WAIT);

        assert_eq!(mode(paths.runtime_dir().unwrap()), 0o700);
        assert_eq!(mode(&daemon.socket), 0o600);
        let Reply::Status(status) = daemon.call(Command::Status).unwrap() else {
            panic!("expected a status reply");
        };
        assert_eq!(status.pid, std::process::id());
        assert!(status.schema_version >= 1);

        let socket = daemon.socket.clone();
        daemon.stop();
        assert!(!socket.exists());
    }

    #[test]
    fn a_stop_request_ends_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = start(&paths_in(dir.path()), WAIT);

        assert_eq!(daemon.call(Command::Stop).unwrap(), Reply::Stopping);

        daemon.thread.join().unwrap();
        assert!(!daemon.socket.exists());
    }

    #[test]
    fn a_second_instance_is_refused_and_the_first_keeps_serving() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let daemon = start(&paths, WAIT);

        assert!(matches!(
            run(&paths, None),
            Err(DaemonError::AlreadyRunning)
        ));

        assert!(daemon.call(Command::Status).is_ok());
        daemon.stop();
    }

    #[test]
    fn a_shared_database_is_enough_to_refuse_a_second_instance() {
        let dir = tempfile::tempdir().unwrap();
        let other_runtime = tempfile::tempdir().unwrap();
        let daemon = start(&paths_in(dir.path()), WAIT);
        let second = Paths::resolve(|name| match name {
            "XDG_RUNTIME_DIR" => Some(other_runtime.path().into()),
            _ => Some(dir.path().into()),
        })
        .unwrap();

        assert!(matches!(
            run(&second, None),
            Err(DaemonError::AlreadyRunning)
        ));
        daemon.stop();
    }

    #[test]
    fn recovers_from_a_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        create_private_dir(paths.runtime_dir().unwrap()).unwrap();
        // Dropping a listener leaves its file behind, as a crash would.
        drop(std::os::unix::net::UnixListener::bind(paths.socket_file().unwrap()).unwrap());

        let daemon = start(&paths, WAIT);

        assert!(daemon.call(Command::Status).is_ok());
        daemon.stop();
    }

    #[test]
    fn leaves_a_regular_file_at_the_socket_path_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        create_private_dir(paths.runtime_dir().unwrap()).unwrap();
        let socket = paths.socket_file().unwrap();
        fs::write(&socket, "precious").unwrap();

        assert!(matches!(run(&paths, None), Err(DaemonError::NotASocket(_))));
        assert_eq!(fs::read_to_string(socket).unwrap(), "precious");
    }

    #[test]
    fn project_requests_reach_the_database_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let work = dir.path().canonicalize().unwrap().join("work");
        fs::create_dir(&work).unwrap();
        let add = Command::Project(ProjectRequest::Add {
            path: work.clone().into(),
            name: None,
        });
        let daemon = start(&paths, WAIT);
        assert!(matches!(daemon.call(add), Ok(Reply::Projects(added)) if added.len() == 1));
        daemon.stop();

        let daemon = start(&paths, WAIT);
        let listed = daemon.call(Command::Project(ProjectRequest::List));

        let Ok(Reply::Projects(projects)) = listed else {
            panic!("expected projects, got {listed:?}");
        };
        assert_eq!(projects[0].path, work.into_os_string());
        daemon.stop();
    }

    #[test]
    fn status_reports_the_preference_and_an_unconfigured_sender() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let daemon = start(&paths, WAIT);

        let Reply::Status(status) = daemon.call(Command::Status).unwrap() else {
            panic!("expected a status reply");
        };

        assert_eq!(status.notifications, Some(true));
        assert_eq!(
            status.delivery,
            Some(ipc::DeliveryStatus {
                state: ipc::DeliveryState::Unconfigured,
                queue: Some(ipc::QueueStatus {
                    pending: 0,
                    held: 0,
                    failed: 0,
                }),
            })
        );
        daemon.stop();
    }

    #[test]
    fn notification_preferences_are_changed_over_ipc() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let work = dir.path().canonicalize().unwrap().join("work");
        fs::create_dir(&work).unwrap();
        let daemon = start(&paths, WAIT);
        daemon
            .call(Command::Project(ProjectRequest::Add {
                path: work.into(),
                name: None,
            }))
            .unwrap();

        let project = daemon.call(Command::SetProjectNotifications {
            name: "work".to_owned(),
            enabled: false,
        });
        assert!(matches!(
            project,
            Ok(Reply::ProjectNotifications(ref state))
                if state.name == "work" && !state.enabled && state.global
        ));
        let info = daemon.call(Command::Project(ProjectRequest::Info {
            name: "work".to_owned(),
        }));
        assert!(
            matches!(&info, Ok(Reply::Projects(listed))
                if listed[0].notifications == Some(false)),
            "{info:?}"
        );
        let global = daemon.call(Command::SetNotifications { enabled: false });
        assert!(matches!(
            global,
            Ok(Reply::Notifications { enabled: false })
        ));
        // A project that was never registered is refused, not created.
        let missing = daemon.call(Command::SetProjectNotifications {
            name: "nope".to_owned(),
            enabled: true,
        });
        assert!(matches!(missing, Ok(Reply::Error(_))));
        daemon.stop();
    }

    #[test]
    fn a_completed_turn_is_recorded_and_listed_over_ipc() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let work = dir.path().canonicalize().unwrap().join("work");
        fs::create_dir(&work).unwrap();
        let daemon = start(&paths, WAIT);
        let add = ProjectRequest::Add {
            path: work.clone().into(),
            name: None,
        };
        daemon.call(Command::Project(add)).unwrap();
        let turn = CompletedTurn {
            agent: "claude".to_owned(),
            session_id: "native-1".to_owned(),
            start_dir: work.clone().into(),
            current_dir: work.into(),
        };

        let noted = daemon.call(Command::TurnCompleted(turn)).unwrap();
        let listed = daemon.call(Command::Sessions).unwrap();

        assert_eq!(noted, Reply::Noted { recorded: true });
        let Reply::Sessions { newest, total: 1 } = listed else {
            panic!("expected one session, got {listed:?}");
        };
        assert_eq!(newest[0].native_id, "native-1");
        daemon.stop();
    }

    #[test]
    fn a_reply_too_large_to_send_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        paths.create_data_dir().unwrap();
        let mut database = Database::open(&paths.database_file()).unwrap();
        for index in 0..400 {
            let path = format!("/{index}/{}", "a".repeat(200));
            let project = Project {
                id: ProjectId::random(),
                name: ProjectName::new(format!("p{index}")).unwrap(),
                path: AbsolutePath::new(path).unwrap(),
                enabled: true,
            };
            database.add_project(&project).unwrap();
        }
        drop(database);
        let daemon = start(&paths, WAIT);

        let reply = daemon.call(Command::Project(ProjectRequest::List));

        assert!(
            matches!(&reply, Ok(Reply::Error(message)) if message.contains("too large")),
            "{reply:?}"
        );
        daemon.stop();
    }

    #[test]
    fn bad_frames_are_rejected_without_harming_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = start(&paths_in(dir.path()), WAIT);
        let framed = |payload: &[u8]| {
            let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
            frame.extend_from_slice(payload);
            frame
        };
        let error_of = |bytes: &[u8]| match ipc::decode::<Response>(&bytes[4..]).unwrap().reply {
            Reply::Error(message) => message,
            other => panic!("expected an error, got {other:?}"),
        };

        assert!(error_of(&daemon.raw(&u32::MAX.to_be_bytes())).contains("outside"));
        assert!(error_of(&daemon.raw(&framed(b"junk"))).contains("malformed"));
        // A newer client recognises an older daemon by exactly this reply.
        let unknown = framed(br#"{"version":1,"command":{"teleport":{}}}"#);
        assert_eq!(error_of(&daemon.raw(&unknown)), "malformed message");
        let future = framed(br#"{"version":9,"command":"stop"}"#);
        assert!(error_of(&daemon.raw(&future)).contains("version 9"));
        // Truncated: the header promises more than is sent.
        assert!(daemon.raw(&[0, 0, 0, 9, b'{']).is_empty());

        assert!(daemon.call(Command::Status).is_ok());
        daemon.stop();
    }

    #[test]
    fn an_idle_client_is_dropped_after_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = start(&paths_in(dir.path()), Duration::from_millis(100));
        let mut idle = ClientStream::connect(&daemon.socket).unwrap();
        idle.set_read_timeout(Some(WAIT)).unwrap();

        assert_eq!(idle.read(&mut [0]).unwrap(), 0);
        daemon.stop();
    }

    #[test]
    fn an_idle_client_cannot_block_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = start(&paths_in(dir.path()), Duration::from_secs(60));
        let _idle = ClientStream::connect(&daemon.socket).unwrap();
        // Served after the idle client, so that one has been accepted.
        daemon.call(Command::Status).unwrap();

        let begun = Instant::now();
        daemon.stop();

        assert!(begun.elapsed() < WAIT);
    }
}
