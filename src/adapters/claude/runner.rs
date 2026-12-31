//! Runs one managed process in its own process group, with bounded output, and
//! reports how it ended.
//!
//! The process is the leader of a new group. When it exits, whatever is left in
//! its group is killed, so a run never outlives its own accounting. When the run is
//! stopped (cancellation or the run limit), the group gets SIGTERM, then SIGKILL
//! after a grace period. Only a verified identity is ever signalled, and the group
//! is addressed by the leader's PID, which cannot be reused while the group exists.
//!
//! The leader is reaped only after its group and every process carrying the run's
//! marker have been signalled. Until then its PID stays reserved, so the group id
//! cannot belong to anything else.
//!
//! Limits (Architecture §4.1, "Containment"): a descendant that clears its
//! environment is not found by its marker, and a daemon crash can leave processes
//! running until the next start. The systemd service cgroup covers that case.
//! Foreground mode does not.

use std::{
    collections::BTreeSet,
    io,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    sync::{Mutex, PoisonError},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Child,
    sync::watch,
    task::JoinHandle,
    time,
};

use super::run::Exit;
use crate::adapters::process::{self, Identity};

/// The environment entry that marks a run's processes, so they can be found after
/// the daemon has lost its record of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub name: &'static str,
    pub value: String,
}

/// The leaders started and not yet reaped. The daemon is a subreaper, so its orphan
/// reaper must not take a leader from the run that owns it. Held across a spawn and
/// across a reap scan, so a new leader is always in the set before a scan can see it.
static LEADERS: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

/// Largest standard output kept. A result above this is treated as incomplete, so
/// the run is uncertain rather than sent truncated. The outbox takes 2 MiB of reply,
/// so a result that fits here can still be left out with a notice.
pub const MAX_STDOUT: usize = 8 * 1024 * 1024;

/// Largest standard error kept. Only two refusal phrases are read from it.
const MAX_STDERR: usize = 4096;

/// Time between SIGTERM and SIGKILL when a run is stopped.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Time the output readers and the prompt writer may take to finish once the
/// process has ended. A descendant holding a pipe open cannot keep us waiting longer.
const DRAIN: Duration = Duration::from_secs(5);

/// The longest a run may take before it is stopped.
pub const RUN_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// Why the runner stopped a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    TimedOut,
}

/// A started process, before its prompt is sent. Its identity can be recorded
/// before any of its output is read.
pub struct Started {
    child: Child,
    pid: u32,
    marker: Marker,
}

/// How a process ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub exit: Exit,
    pub stdout: Vec<u8>,
    /// Whether output was dropped, or could not be read to its end.
    pub stdout_incomplete: bool,
    pub stderr: Vec<u8>,
    /// Set when the runner stopped the process. A valid result may still have been
    /// written before the stop.
    pub stop: Option<Stop>,
    /// Whether every process of the run was confirmed stopped. When false, something
    /// may still be running, so the run cannot be settled as finished.
    pub contained: bool,
}

/// Starts `command` as the leader of a new process group, with its standard
/// streams piped and `marker` in its environment. Nothing is written to it yet.
pub fn start(mut command: Command, marker: Marker) -> io::Result<Started> {
    command.process_group(0);
    command
        .env(marker.name, &marker.value)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut leaders = LEADERS.lock().unwrap_or_else(PoisonError::into_inner);
    let child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("the process ended before it could be recorded"))?;
    leaders.insert(pid);
    Ok(Started { child, pid, marker })
}

/// Reaps the orphans this daemon adopted, except the leaders still owned by a run.
/// Returns how many were reaped.
pub fn reap_orphans() -> io::Result<usize> {
    let leaders = LEADERS.lock().unwrap_or_else(PoisonError::into_inner);
    process::reap_orphans(&leaders)
}

impl Started {
    /// The process as it is now. Record it before calling [`Started::finish`].
    pub fn identity(&self) -> io::Result<Identity> {
        process::identity(self.pid)
    }

    /// Sends `prompt` on standard input, then waits for the process. Output is kept
    /// up to its limit and the rest is read and dropped. Waiting stops early if
    /// `stop` becomes `true` or the run limit passes.
    pub async fn finish(mut self, prompt: Vec<u8>, mut stop: watch::Receiver<bool>) -> Finished {
        let mut stdin = self.child.stdin.take();
        let writer = tokio::spawn(async move {
            if let Some(stdin) = stdin.as_mut() {
                // A process that stops reading ends the write with an error, which the
                // exit status will explain.
                let _ = stdin.write_all(&prompt).await;
            }
        });
        let out = tokio::spawn(read_bounded(self.child.stdout.take(), MAX_STDOUT));
        let err = tokio::spawn(read_bounded(self.child.stderr.take(), MAX_STDERR));

        let mut stop_reason = None;
        let mut contained = true;
        let observed = tokio::select! {
            result = leader_exited(self.pid) => result,
            reason = stop_or_limit(&mut stop) => {
                stop_reason = Some(reason);
                // SIGTERM is only a courtesy: SIGKILL follows if the group is still there.
                let _ = process::signal_group(self.pid, libc::SIGTERM);
                match time::timeout(STOP_GRACE, leader_exited(self.pid)).await {
                    Ok(result) => result,
                    Err(_) => {
                        contained &= process::signal_group(self.pid, libc::SIGKILL).is_ok();
                        leader_exited(self.pid).await
                    }
                }
            }
        };

        match observed {
            Ok(()) => {
                // The leader is still unreaped, so its PID and group id are reserved for
                // these signals. A descendant may have left the group, so the marker finds
                // it too. Nothing a run starts is left running after it.
                contained &= process::signal_group(self.pid, libc::SIGKILL).is_ok();
                let marker = self.marker.clone();
                let swept = tokio::task::spawn_blocking(move || {
                    process::signal_marked(marker.name, &marker.value, libc::SIGKILL)
                })
                .await;
                match swept {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        tracing::error!(%error, "a process of the run could not be confirmed stopped");
                        contained = false;
                    }
                    Err(error) => {
                        tracing::error!(%error, "a process of the run could not be confirmed stopped");
                        contained = false;
                    }
                }
            }
            Err(error) => {
                // Without an observed exit the leader's PID cannot be reserved, so no
                // signal goes to it or its group by PID. Only the child's own handle kills it.
                tracing::error!(%error, "a run's leader could not be observed");
                contained = false;
                let _ = self.child.start_kill();
            }
        }
        let status = match time::timeout(STOP_GRACE, self.child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                contained = false;
                Err(io::Error::other("the leader did not end"))
            }
        };
        // Reaped, so the PID may be reused from now on and no longer needs protection.
        LEADERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.pid);

        let ((stdout, stdout_incomplete), (stderr, _), ()) = tokio::join!(
            async { settle(out).await.unwrap_or((Vec::new(), true)) },
            async { settle(err).await.unwrap_or((Vec::new(), false)) },
            async {
                let _ = settle(writer).await;
            },
        );

        Finished {
            exit: match status {
                Ok(status) if status.success() => Exit::Success,
                _ => Exit::Failure,
            },
            stdout,
            stdout_incomplete,
            stderr,
            stop: stop_reason,
            contained,
        }
    }
}

/// Resolves when a stop is requested, or the run limit passes. A dropped sender
/// cannot request a stop, so it leaves only the limit.
async fn stop_or_limit(stop: &mut watch::Receiver<bool>) -> Stop {
    tokio::select! {
        () = stop_requested(stop) => Stop::Cancelled,
        () = time::sleep(RUN_LIMIT) => Stop::TimedOut,
    }
}

async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|stopped| *stopped).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Resolves once the leader has exited, without reaping it. The wait is blocking,
/// so it runs on the blocking pool. An error means the exit was not observed.
async fn leader_exited(pid: u32) -> io::Result<()> {
    match tokio::task::spawn_blocking(move || process::wait_until_exited(pid)).await {
        Ok(result) => result,
        Err(error) => Err(io::Error::other(error)),
    }
}

/// Reads up to `limit` bytes and drops the rest, so the writer is never blocked on a
/// full pipe. The flag is set when anything was dropped or a read failed.
async fn read_bounded(reader: Option<impl AsyncRead + Unpin>, limit: usize) -> (Vec<u8>, bool) {
    let Some(mut reader) = reader else {
        return (Vec::new(), false);
    };
    let mut kept = Vec::new();
    let mut incomplete = false;
    let mut chunk = vec![0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                let room = limit - kept.len();
                if read <= room {
                    kept.extend_from_slice(&chunk[..read]);
                } else {
                    kept.extend_from_slice(&chunk[..room]);
                    incomplete = true;
                }
            }
            Err(_) => {
                incomplete = true;
                break;
            }
        }
    }
    (kept, incomplete)
}

/// Waits briefly for a helper task. A task still running after the drain limit is
/// aborted and reported as having no result.
async fn settle<T>(task: JoinHandle<T>) -> Option<T> {
    let abort = task.abort_handle();
    match time::timeout(DRAIN, task).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(_)) => None,
        Err(_) => {
            abort.abort();
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]).current_dir(Path::new("/"));
        command
    }

    fn never_stopped() -> (watch::Sender<bool>, watch::Receiver<bool>) {
        watch::channel(false)
    }

    const MARKER_NAME: &str = "DETACHD_RUNNER_TEST";

    /// Each test uses its own value, so parallel tests never see each other's processes.
    fn marked(value: &str) -> Marker {
        Marker {
            name: MARKER_NAME,
            value: value.to_owned(),
        }
    }

    #[tokio::test]
    async fn the_prompt_is_sent_on_standard_input_and_the_output_is_kept() {
        let started = start(sh("cat"), marked("prompt")).unwrap();
        let (_tx, rx) = never_stopped();
        let finished = started.finish(b"hello prompt".to_vec(), rx).await;
        assert_eq!(finished.exit, Exit::Success);
        assert_eq!(finished.stdout, b"hello prompt");
        assert!(!finished.stdout_incomplete);
        assert_eq!(finished.stop, None);
    }

    #[tokio::test]
    async fn output_beyond_the_limit_is_dropped_and_marked_incomplete() {
        let script = format!("head -c {} /dev/zero", MAX_STDOUT + 1);
        let started = start(sh(&script), marked("limit")).unwrap();
        let (_tx, rx) = never_stopped();
        let finished = started.finish(Vec::new(), rx).await;
        assert_eq!(finished.exit, Exit::Success);
        assert_eq!(finished.stdout.len(), MAX_STDOUT);
        assert!(finished.stdout_incomplete);
    }

    #[tokio::test]
    async fn standard_error_is_kept_only_up_to_its_limit_and_a_failure_is_a_failure() {
        let started = start(sh("printf 'refused' >&2; exit 3"), marked("stderr")).unwrap();
        let (_tx, rx) = never_stopped();
        let finished = started.finish(Vec::new(), rx).await;
        assert_eq!(finished.exit, Exit::Failure);
        assert_eq!(finished.stderr, b"refused");
    }

    #[tokio::test]
    async fn a_descendant_left_in_the_group_is_killed_when_the_leader_ends() {
        // The background job keeps the output pipe open. The run must still end
        // promptly with the leader's output, and not wait for the descendant.
        let started = start(sh("sleep 30 & echo done"), marked("descendant")).unwrap();
        let (_tx, rx) = never_stopped();
        let finished = started.finish(Vec::new(), rx).await;
        assert_eq!(finished.stdout, b"done\n");
        assert!(!finished.stdout_incomplete);
    }

    #[tokio::test]
    async fn a_descendant_that_leaves_the_group_is_killed_by_its_marker() {
        // `setsid` moves the background job into a session of its own, so only the
        // marker can find it. The run must end and leave no marked process behind.
        let started = start(sh("setsid sleep 30 & echo done"), marked("escaped")).unwrap();
        let (_tx, rx) = never_stopped();
        let finished = started.finish(Vec::new(), rx).await;
        assert_eq!(finished.stdout, b"done\n");
        assert!(
            process::pids_with_marker(MARKER_NAME, "escaped")
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_stop_ends_the_whole_group_and_is_reported_as_a_stop() {
        let started = start(sh("sleep 30"), marked("stop")).unwrap();
        let (tx, rx) = never_stopped();
        tx.send(true).unwrap();
        let finished = started.finish(Vec::new(), rx).await;
        assert_eq!(finished.exit, Exit::Failure);
        assert_eq!(finished.stop, Some(Stop::Cancelled));
    }

    #[tokio::test]
    async fn the_recorded_identity_names_the_process_until_it_is_reaped() {
        let started = start(sh("cat"), marked("identity")).unwrap();
        let identity = started.identity().unwrap();
        assert!(process::is_recorded(&identity, MARKER_NAME, "identity"));
        let (_tx, rx) = never_stopped();
        started.finish(Vec::new(), rx).await;
        assert!(!process::is_recorded(&identity, MARKER_NAME, "identity"));
    }
}
