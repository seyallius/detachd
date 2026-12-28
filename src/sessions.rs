//! Sessions, discovered from what agents report.
//!
//! An agent's report is untrusted input. A turn is recorded only if the session
//! was started in a project that is registered and enabled, and the agent is not
//! at that moment inside a disabled one.

use std::path::Path;

use crate::adapters::persistence::{StoreError, StoredSession, Worker, WorkerError};
use crate::domain::{
    Access, AgentKind, DomainError, NativeSession, NativeSessionId, Session, SessionId, access,
};
use crate::ipc::{CompletedTurn, Reply, SessionInfo};
use crate::projects::{Directories, ProjectError};
use crate::service::with_causes;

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
    let native = NativeSession {
        agent: turn.agent.parse::<AgentKind>()?,
        id: NativeSessionId::new(turn.session_id)?,
    };
    let start_dir = directories.canonical(Path::new(&turn.start_dir)).await?;
    // Resolved too, so that a symlink cannot hide a disabled project.
    let current_dir = if turn.current_dir == turn.start_dir {
        start_dir.clone()
    } else {
        directories.canonical(Path::new(&turn.current_dir)).await?
    };

    // One job, so that no disable or remove can slip between check and write.
    let recorded = database
        .run(move |db| {
            let projects = db.projects()?;
            if let Access::Disabled(_) = access(projects.clone(), &current_dir) {
                return Ok::<_, StoreError>(false);
            }
            let Access::Allowed(project) = access(projects, &start_dir) else {
                return Ok(false);
            };
            let session = Session {
                id: SessionId::random(),
                project_id: project.id,
                native,
                working_dir: start_dir,
            };
            if db.record_session(&session)? {
                tracing::info!(project = %project.name, "discovered a session");
            }
            Ok(true)
        })
        .await??;
    Ok(recorded)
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
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    use super::*;
    use crate::adapters::persistence::Database;
    use crate::domain::{AbsolutePath, Project, ProjectId, ProjectName};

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
}
