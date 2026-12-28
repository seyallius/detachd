//! The dedicated database thread.
//!
//! SQLite calls block, so async code hands them to one thread that owns the
//! [`Database`] and runs jobs one at a time, in the order submitted.

use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    thread::{self, JoinHandle},
};

use tokio::sync::{mpsc, oneshot};

use super::Database;

/// Jobs waiting for the thread; further callers wait for room.
const QUEUE: usize = 32;

type Job = Box<dyn FnOnce(&mut Database) + Send>;

/// The job was not completed: it panicked, or the thread is gone.
#[derive(Debug, thiserror::Error)]
#[error("the database worker failed; see the daemon log")]
pub(crate) struct WorkerError;

/// Handle to the database thread. Dropping it runs the jobs already queued,
/// closes the database and only then returns.
#[derive(Debug)]
pub(crate) struct Worker {
    // Both are `Some` until `drop`.
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn spawn(mut database: Database) -> io::Result<Self> {
        let (jobs, mut queue) = mpsc::channel::<Job>(QUEUE);
        let thread = thread::Builder::new()
            .name("detachd-db".to_owned())
            .spawn(move || {
                while let Some(job) = queue.blocking_recv() {
                    // One broken job must not take the database away from the
                    // rest. Its transaction rolls back as it unwinds.
                    if catch_unwind(AssertUnwindSafe(|| job(&mut database))).is_err() {
                        tracing::error!("a database job panicked");
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
        })
    }

    /// Runs `job` on the database thread and waits for its result.
    ///
    /// A job, once queued, runs even if the returned future is dropped, so a
    /// caller that gives up cannot tell whether it took effect.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Database) -> T + Send + 'static,
    ) -> Result<T, WorkerError> {
        let (reply, result) = oneshot::channel();
        let job: Job = Box::new(move |database| {
            // The caller may have stopped waiting.
            let _ = reply.send(job(database));
        });
        let jobs = self.jobs.as_ref().ok_or(WorkerError)?;
        jobs.send(job).await.map_err(|_| WorkerError)?;
        result.await.map_err(|_| WorkerError)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Closing the queue first is what lets the thread finish.
        self.jobs = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the database thread panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use super::*;

    fn worker() -> (tempfile::TempDir, Worker) {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::open(&dir.path().join("detachd.db")).unwrap();
        (dir, Worker::spawn(database).unwrap())
    }

    #[tokio::test]
    async fn runs_jobs_off_the_calling_thread() {
        let (_dir, worker) = worker();

        let (name, version) = worker
            .run(|db| {
                let name = thread::current().name().map(str::to_owned);
                (name, db.schema_version().unwrap())
            })
            .await
            .unwrap();

        assert_eq!(name.as_deref(), Some("detachd-db"));
        assert!(version >= 1);
    }

    #[tokio::test]
    async fn a_panicking_job_fails_alone() {
        let (_dir, worker) = worker();

        let failed: Result<(), _> = worker.run(|_| panic!("boom")).await;

        assert!(failed.is_err());
        assert_eq!(worker.run(|_| 1).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn dropping_waits_for_a_job_whose_caller_gave_up() {
        let (_dir, worker) = worker();
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let call = worker.run(move |_| {
            thread::sleep(Duration::from_millis(100));
            flag.store(true, Ordering::SeqCst);
        });
        // Poll once, which queues the job, then abandon the call.
        tokio::select! {
            biased;
            _ = call => {}
            () = std::future::ready(()) => {}
        }

        drop(worker);

        assert!(done.load(Ordering::SeqCst));
    }
}
