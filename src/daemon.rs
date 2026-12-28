//! The foreground daemon: single-instance enforcement, the IPC socket and
//! graceful shutdown.

use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::future::Future;
use std::io;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;

use crate::adapters::persistence::{Database, DatabaseError, Worker};
use crate::ipc::{self, Command, PROTOCOL_VERSION, ProtocolError, Reply, Request, Response};
use crate::paths::{Paths, PathsError, create_private_dir, own_uid};
use crate::projects::{self, Directories};
use crate::sessions;

/// Process exit code for "another daemon is running". The service unit does not
/// restart on it.
pub const ALREADY_RUNNING_EXIT: u8 = 75;

const MAX_CONNECTIONS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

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
    #[error("cannot start the database thread")]
    DatabaseThread(#[source] io::Error),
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
/// touching anything.
pub fn run(paths: &Paths) -> Result<(), DaemonError> {
    run_as(current_uid()?, paths)
}

/// [`run`] with the user id injected, so that refusing root can be tested.
fn run_as(uid: u32, paths: &Paths) -> Result<(), DaemonError> {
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
        Daemon::bind(paths)?.serve(shutdown).await;
        Ok::<(), DaemonError>(())
    })?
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
    /// Closes the database when the last reference goes, before the locks do.
    database: Worker,
    directories: Directories,
}

impl Daemon {
    /// Takes the instance locks, opens the database and binds the socket. Must
    /// be called inside a Tokio runtime.
    fn bind(paths: &Paths) -> Result<Self, DaemonError> {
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

        let database = Database::open(&paths.database_file())?;
        let schema_version = database.schema_version()?;
        let database = Worker::spawn(database).map_err(DaemonError::DatabaseThread)?;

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
            }),
            io_timeout: IO_TIMEOUT,
            drain_timeout: DRAIN_TIMEOUT,
            _locks: locks,
        })
    }

    /// Serves until `shutdown` resolves or a client asks to stop, then gives
    /// in-flight connections a bounded time to finish.
    async fn serve(self, shutdown: impl Future<Output = ()>) {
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
        let drain = async { while tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(self.drain_timeout, drain)
            .await
            .is_err()
        {
            tracing::warn!("abandoning connections that did not finish in time");
            tasks.shutdown().await;
        }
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
    let request = match ipc::payload_len(header) {
        Ok(len) => {
            let mut payload = vec![0; len];
            stream.read_exact(&mut payload).await?;
            ipc::decode::<Request>(&payload)
        }
        Err(error) => Err(error),
    };
    let (reply, stop) = respond(request, context).await;
    let frame = response_frame(reply).map_err(io::Error::other)?;
    let written = stream.write_all(&frame).await;
    // An accepted stop request stands even if the client has already gone.
    if stop {
        return Ok(true);
    }
    written.map(|()| false)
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

async fn respond(request: Result<Request, ProtocolError>, context: &Context) -> (Reply, bool) {
    match request.map(|request| request.command) {
        Ok(Command::Status) => {
            let status = ipc::Status {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                uptime_secs: context.started.elapsed().as_secs(),
                schema_version: context.schema_version,
                data_dir: context.data_dir.clone(),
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
        Err(error) => {
            tracing::debug!(%error, "rejected a request");
            (Reply::Error(error.to_string()), false)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream as ClientStream;
    use std::thread::JoinHandle;

    use tokio::sync::oneshot;

    use super::*;
    use crate::domain::{AbsolutePath, Project, ProjectId, ProjectName};
    use crate::ipc::{CallError, CompletedTurn, ProjectRequest};

    const WAIT: Duration = Duration::from_secs(5);

    fn paths_in(dir: &Path) -> Paths {
        let base = OsString::from(dir);
        Paths::resolve(|name| name.starts_with("XDG_").then(|| base.clone())).unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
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
                let mut daemon = Daemon::bind(&paths).unwrap();
                daemon.io_timeout = io_timeout;
                daemon.drain_timeout = Duration::from_millis(200);
                ready.send(()).unwrap();
                daemon
                    .serve(async {
                        let _ = stopped.await;
                    })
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

        assert!(matches!(run_as(0, &paths), Err(DaemonError::Root)));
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

        assert!(matches!(run(&paths), Err(DaemonError::AlreadyRunning)));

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

        assert!(matches!(run(&second), Err(DaemonError::AlreadyRunning)));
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

        assert!(matches!(run(&paths), Err(DaemonError::NotASocket(_))));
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
