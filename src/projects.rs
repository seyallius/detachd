//! The project registry: what the daemon does for each project request.
//!
//! The database work runs on the database thread and nothing else does. Project
//! directories are looked at separately, through [`Directories`], so that one on
//! a mount that stopped answering cannot hold up the database.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::{sync::Semaphore, task::JoinSet};

use crate::{
    adapters::persistence::{Database, StoreError, Worker, WorkerError},
    domain::{AbsolutePath, Access, DomainError, Project, ProjectId, ProjectName, access},
    ipc::{ProjectInfo, ProjectNotifications, ProjectRequest, Reply},
    service::with_causes,
};

/// Longest wait for one round of directory checks. A request makes at most two
/// rounds, which must fit within the 5 s that client and daemon allow.
const PATIENCE: Duration = Duration::from_secs(2);

/// Most directory checks running at once, stuck ones included.
const CHECKS: usize = 16;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProjectError {
    #[error("the path {} is not absolute", .0.display())]
    Relative(PathBuf),
    #[error("cannot use {} as a directory", .path.display())]
    Directory { path: PathBuf, source: io::Error },
    #[error("the filesystem did not answer for {}; nothing was changed", .0.display())]
    Stalled(PathBuf),
    #[error("cannot derive a project name from {}; choose one with --name", .0.display())]
    NoDefaultName(PathBuf),
    #[error(transparent)]
    Name(#[from] DomainError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
}

/// Looks at project directories, on Tokio's blocking pool.
///
/// A check that has started cannot be cancelled. Its caller gives up after
/// `patience`, but the thread keeps its permit until the kernel returns, which
/// bounds how many can be stuck.
///
/// shortcut: stuck checks against a dead mount (repeated requests, or many
/// projects on it) can use every permit, after which healthy directories read as
/// unavailable too until it answers; track stuck paths if that is ever hit.
#[derive(Clone)]
pub(crate) struct Directories {
    /// Replaced in tests, which cannot create a hung mount.
    resolve: fn(&Path) -> io::Result<PathBuf>,
    permits: Arc<Semaphore>,
    patience: Duration,
}

impl Default for Directories {
    fn default() -> Self {
        Self {
            resolve: resolve_directory,
            permits: Arc::new(Semaphore::new(CHECKS)),
            patience: PATIENCE,
        }
    }
}

impl Directories {
    /// The canonical form of the directory at `path`, or `None` if the
    /// filesystem did not answer in time.
    async fn check(&self, path: PathBuf) -> Option<io::Result<PathBuf>> {
        let resolve = self.resolve;
        let permits = Arc::clone(&self.permits);
        let check = async move {
            let permit = permits.acquire_owned().await.map_err(io::Error::other)?;
            let task = tokio::task::spawn_blocking(move || {
                // Released when the check ends, not when its caller gives up.
                let _permit = permit;
                resolve(&path)
            });
            task.await
                .unwrap_or_else(|panic| Err(io::Error::other(panic)))
        };
        tokio::time::timeout(self.patience, check).await.ok()
    }

    /// The canonical form of an existing, readable directory, with every symlink
    /// resolved. Only absolute input is accepted: the daemon's working directory
    /// means nothing to a client.
    pub(crate) async fn canonical(&self, path: &Path) -> Result<AbsolutePath, ProjectError> {
        if !path.is_absolute() {
            return Err(ProjectError::Relative(path.to_owned()));
        }
        let Some(found) = self.check(path.to_owned()).await else {
            return Err(ProjectError::Stalled(path.to_owned()));
        };
        let canonical = found.map_err(|source| ProjectError::Directory {
            path: path.to_owned(),
            source,
        })?;
        Ok(AbsolutePath::new(canonical)?)
    }

    /// Reports each project with whether its directory answers and still resolves
    /// to itself, rather than having been replaced by a symlink elsewhere. All
    /// are checked at once, so a stalled one does not hide the others.
    async fn describe(&self, projects: Vec<(Project, Option<bool>)>) -> Vec<ProjectInfo> {
        let mut checks = JoinSet::new();
        for (index, (project, _)) in projects.iter().enumerate() {
            let directories = self.clone();
            let path = project.path.as_path().to_owned();
            checks.spawn(async move {
                let found = directories.check(path.clone()).await;
                (index, matches!(found, Some(Ok(found)) if found == path))
            });
        }
        let mut available = vec![false; projects.len()];
        while let Some(check) = checks.join_next().await {
            // A check that failed leaves its project unavailable.
            if let Ok((index, found)) = check {
                available[index] = found;
            }
        }
        projects
            .into_iter()
            .zip(available)
            .map(|((project, notifications), available)| {
                info(project, available, notifications)
            })
            .collect()
    }
}

/// Canonicalizes `path` and fails unless it is a directory we can list. Blocks
/// for as long as the filesystem does.
fn resolve_directory(path: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    fs::read_dir(&canonical)?;
    Ok(canonical)
}

/// Carries out one request. Failures become [`Reply::Error`] with their causes.
pub(crate) async fn handle(
    database: &Worker,
    directories: &Directories,
    request: ProjectRequest,
) -> Reply {
    match execute(database, directories, request).await {
        Ok(projects) => Reply::Projects(directories.describe(projects).await),
        Err(error) => Reply::Error(with_causes(&error)),
    }
}

/// The projects a request concerns: all of them for `List`, none for a `Which`
/// that matches nothing, otherwise exactly one.
async fn execute(
    database: &Worker,
    directories: &Directories,
    request: ProjectRequest,
) -> Result<Vec<(Project, Option<bool>)>, ProjectError> {
    let project = match request {
        ProjectRequest::List => {
            return Ok(database
                .run(|db| -> Result<_, StoreError> {
                    let projects = db.projects()?;
                    with_preferences(db, projects)
                })
                .await??);
        }
        ProjectRequest::Which { path } => {
            let dir = directories.canonical(Path::new(&path)).await?;
            let projects = database.run(|db| db.projects()).await??;
            return Ok(match access(projects, &dir) {
                Access::Allowed(project) | Access::Disabled(project) => vec![(project, None)],
                Access::Unregistered => Vec::new(),
            });
        }
        ProjectRequest::Add { path, name } => {
            let name = name.map(ProjectName::new).transpose()?;
            // Before the database job: a check that never returns, or returns
            // too late, registers nothing.
            let path = directories.canonical(Path::new(&path)).await?;
            let project = new_project(path, name)?;
            database
                .run(move |db| db.add_project(&project).map(|()| project))
                .await??
        }
        ProjectRequest::Info { name } => {
            let name = ProjectName::new(name)?;
            let listed = database
                .run(move |db| -> Result<_, StoreError> {
                    let project = db.project(&name)?;
                    let enabled = db.project_notifications(&project.id)?;
                    Ok((project, Some(enabled)))
                })
                .await??;
            return Ok(vec![listed]);
        }
        ProjectRequest::Rename { name, new_name } => {
            let (name, new_name) = (ProjectName::new(name)?, ProjectName::new(new_name)?);
            database
                .run(move |db| db.rename_project(&name, new_name))
                .await??
        }
        ProjectRequest::SetEnabled { name, enabled } => {
            let name = ProjectName::new(name)?;
            database
                .run(move |db| db.set_project_enabled(&name, enabled))
                .await??
        }
        ProjectRequest::Remove { name } => {
            let name = ProjectName::new(name)?;
            database.run(move |db| db.remove_project(&name)).await??
        }
    };
    Ok(vec![(project, None)])
}

/// Each project with its own notification preference, read in the same database
/// job as the projects, so one listing is one consistent read.
fn with_preferences(
    db: &Database,
    projects: Vec<Project>,
) -> Result<Vec<(Project, Option<bool>)>, StoreError> {
    projects
        .into_iter()
        .map(|project| {
            let enabled = db.project_notifications(&project.id)?;
            Ok((project, Some(enabled)))
        })
        .collect()
}

/// A new enabled project, named after its directory unless a name was chosen.
fn new_project(path: AbsolutePath, name: Option<ProjectName>) -> Result<Project, ProjectError> {
    let name = match name {
        Some(name) => name,
        None => default_name(path.as_path())?,
    };
    Ok(Project {
        id: ProjectId::random(),
        name,
        path,
        enabled: true,
    })
}

/// The directory's own name, if it is already a valid project name. It is never
/// altered to fit: a surprising name is worse than being asked for one.
fn default_name(path: &Path) -> Result<ProjectName, ProjectError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| ProjectName::new(name).ok())
        .ok_or_else(|| ProjectError::NoDefaultName(path.to_owned()))
}

/// Sets the global notification preference. Off discards every waiting
/// notification for all destinations, in the same job as the change.
pub(crate) async fn set_notifications(database: &Worker, enabled: bool) -> Reply {
    let set = async {
        database
            .run(move |db| db.set_notifications_enabled(enabled))
            .await??;
        Ok::<_, ProjectError>(Reply::Notifications { enabled })
    };
    set.await
        .unwrap_or_else(|error| Reply::Error(with_causes(&error)))
}

/// Sets one project's notification preference and reports the global one too,
/// so a reply can say when a project is on but a global mute still holds.
pub(crate) async fn set_project_notifications(
    database: &Worker,
    name: String,
    enabled: bool,
) -> Reply {
    let set = async {
        let name = ProjectName::new(name)?;
        let (project, global) = database
            .run(move |db| -> Result<_, StoreError> {
                let project = db.set_project_notifications(&name, enabled)?;
                Ok((project, db.notifications_enabled()?))
            })
            .await??;
        Ok::<_, ProjectError>(Reply::ProjectNotifications(ProjectNotifications {
            name: project.name.as_str().to_owned(),
            enabled,
            global,
        }))
    };
    set.await
        .unwrap_or_else(|error| Reply::Error(with_causes(&error)))
}

fn info(project: Project, available: bool, notifications: Option<bool>) -> ProjectInfo {
    ProjectInfo {
        available,
        name: project.name.as_str().to_owned(),
        path: project.path.as_path().as_os_str().to_owned(),
        enabled: project.enabled,
        notifications,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::{OsStr, OsString},
        os::unix::{ffi::OsStrExt, fs::symlink},
        thread,
    };

    use super::*;
    use crate::adapters::persistence::Database;

    /// How long [`slow_mount`] takes. Finite, because a test's runtime waits for
    /// its blocking tasks.
    const STALL: Duration = Duration::from_secs(1);
    /// Much shorter than [`STALL`], yet ample for a healthy directory.
    const SHORT: Duration = Duration::from_millis(200);

    /// A filesystem that is slow to answer for anything under a directory called
    /// `stalled`, as a struggling network mount would be.
    fn slow_mount(path: &Path) -> io::Result<PathBuf> {
        if path.iter().any(|part| part == "stalled") {
            thread::sleep(STALL);
        }
        resolve_directory(path)
    }

    fn slow_directories(patience: Duration, permits: usize) -> Directories {
        Directories {
            resolve: slow_mount,
            permits: Arc::new(Semaphore::new(permits)),
            patience,
        }
    }

    /// A database and a scratch tree whose root is already canonical.
    struct Fixture {
        runtime: tokio::runtime::Runtime,
        database: Worker,
        directories: Directories,
        root: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let database = Database::open(&root.join("detachd.db")).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            Self {
                runtime,
                database: Worker::spawn(database).unwrap(),
                directories: Directories::default(),
                root,
                _dir: dir,
            }
        }

        fn mkdir(&self, relative: &str) -> PathBuf {
            let path = self.root.join(relative);
            fs::create_dir_all(&path).unwrap();
            path
        }

        fn send(&mut self, request: ProjectRequest) -> Reply {
            self.runtime
                .block_on(handle(&self.database, &self.directories, request))
        }

        fn add(&mut self, path: &Path, name: Option<&str>) -> Reply {
            self.send(ProjectRequest::Add {
                path: path.into(),
                name: name.map(str::to_owned),
            })
        }

        fn which(&mut self, path: &Path) -> Vec<ProjectInfo> {
            projects(self.send(ProjectRequest::Which { path: path.into() }))
        }
    }

    fn projects(reply: Reply) -> Vec<ProjectInfo> {
        match reply {
            Reply::Projects(projects) => projects,
            other => panic!("expected projects, got {other:?}"),
        }
    }

    fn error(reply: Reply) -> String {
        match reply {
            Reply::Error(message) => message,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn adds_a_directory_under_its_own_name() {
        let mut fixture = Fixture::new();
        let app = fixture.mkdir("app");

        let added = projects(fixture.add(&app, None));

        let expected = ProjectInfo {
            name: "app".to_owned(),
            path: app.into_os_string(),
            enabled: true,
            available: true,
            notifications: None,
        };
        assert_eq!(added, [expected]);
    }

    #[test]
    fn stores_the_canonical_path_so_a_symlink_is_not_a_second_project() {
        let mut fixture = Fixture::new();
        let app = fixture.mkdir("app");
        fixture.mkdir("app/src");
        let link = fixture.root.join("link");
        symlink(&app, &link).unwrap();

        let added = projects(fixture.add(&link.join("src/.."), Some("linked")));
        let again = error(fixture.add(&app, Some("direct")));

        assert_eq!(added[0].path, app.as_os_str());
        assert!(again.contains("already registered as `linked`"), "{again}");
    }

    #[test]
    fn rejects_what_is_not_an_absolute_existing_directory() {
        let mut fixture = Fixture::new();
        let file = fixture.root.join("file");
        fs::write(&file, "").unwrap();
        let missing = fixture.root.join("missing");

        for bad in [Path::new("relative"), &file, &missing] {
            error(fixture.add(bad, Some("x")));
        }
        assert!(projects(fixture.send(ProjectRequest::List)).is_empty());
    }

    #[test]
    fn asks_for_a_name_rather_than_altering_one() {
        let mut fixture = Fixture::new();
        let spaced = fixture.mkdir("my app");
        let odd = fixture.root.join(OsStr::from_bytes(b"caf\xff"));
        fs::create_dir(&odd).unwrap();

        for dir in [spaced.as_path(), &odd, Path::new("/")] {
            let message = error(fixture.add(dir, None));
            assert!(message.contains("--name"), "{message}");
        }
        let added = projects(fixture.add(&odd, Some("cafe")));
        assert_eq!(added[0].path, OsString::from(odd));
    }

    #[test]
    fn invalid_names_from_a_client_are_rejected() {
        let mut fixture = Fixture::new();
        let app = fixture.mkdir("app");

        assert!(error(fixture.add(&app, Some("a b"))).contains("invalid character"));
        let info = ProjectRequest::Info {
            name: "../etc".to_owned(),
        };
        assert!(error(fixture.send(info)).contains("invalid character"));
    }

    #[test]
    fn which_resolves_symlinks_before_matching() {
        let mut fixture = Fixture::new();
        let outer = fixture.mkdir("work");
        let private = fixture.mkdir("work/private");
        let elsewhere = fixture.mkdir("elsewhere");
        fixture.add(&outer, None);
        fixture.add(&private, None);
        fixture.send(ProjectRequest::SetEnabled {
            name: "private".to_owned(),
            enabled: false,
        });
        // Looks like it is inside `work`, but leads out of it.
        symlink(elsewhere, outer.join("escape")).unwrap();
        // Looks like it is outside, but leads into the disabled project.
        symlink(private, fixture.root.join("shortcut")).unwrap();

        assert!(fixture.which(&outer.join("escape")).is_empty());
        let owner = fixture.which(&fixture.root.join("shortcut"));
        assert_eq!(owner[0].name, "private");
        assert!(!owner[0].enabled);
    }

    #[test]
    fn a_removed_or_replaced_directory_is_unavailable() {
        let mut fixture = Fixture::new();
        let gone = fixture.mkdir("gone");
        let swapped = fixture.mkdir("swapped");
        let target = fixture.mkdir("target");
        fixture.add(&gone, None);
        fixture.add(&swapped, None);

        fs::remove_dir(gone).unwrap();
        fs::remove_dir(&swapped).unwrap();
        symlink(target, swapped).unwrap();

        let listed = projects(fixture.send(ProjectRequest::List));
        assert!(
            listed.iter().all(|project| !project.available),
            "{listed:?}"
        );
    }

    #[test]
    fn database_work_is_not_held_up_by_a_stalled_directory() {
        let mut fixture = Fixture::new();
        let healthy = fixture.mkdir("healthy");
        let stalled = fixture.mkdir("stalled");
        fixture.add(&healthy, None);
        // Patient enough that the add is still waiting when the rename is done.
        let directories = slow_directories(STALL * 5, CHECKS);
        let database = &fixture.database;

        fixture.runtime.block_on(async {
            let add = ProjectRequest::Add {
                path: stalled.into(),
                name: None,
            };
            let rename = ProjectRequest::Rename {
                name: "healthy".to_owned(),
                new_name: "renamed".to_owned(),
            };
            tokio::select! {
                biased;
                _ = handle(database, &directories, add) => panic!("the stalled add came first"),
                reply = handle(database, &directories, rename) => {
                    assert_eq!(projects(reply)[0].name, "renamed");
                }
            }
        });
    }

    #[test]
    fn an_add_that_times_out_registers_nothing_even_later() {
        let mut fixture = Fixture::new();
        let stalled = fixture.mkdir("stalled");
        fixture.directories = slow_directories(SHORT, CHECKS);

        let refused = error(fixture.add(&stalled, None));
        thread::sleep(STALL);

        assert!(refused.contains("did not answer"), "{refused}");
        assert!(projects(fixture.send(ProjectRequest::List)).is_empty());
    }

    #[test]
    fn a_stalled_project_reads_as_unavailable_and_can_still_be_disabled() {
        let mut fixture = Fixture::new();
        let healthy = fixture.mkdir("healthy");
        let stalled = fixture.mkdir("stalled");
        fixture.add(&healthy, None);
        fixture.add(&stalled, None);
        fixture.directories = slow_directories(SHORT, CHECKS);
        let state = |listed: Vec<ProjectInfo>| {
            listed
                .into_iter()
                .map(|project| (project.name, project.enabled, project.available))
                .collect::<Vec<_>>()
        };

        let disabled = fixture.send(ProjectRequest::SetEnabled {
            name: "stalled".to_owned(),
            enabled: false,
        });
        let listed = fixture.send(ProjectRequest::List);

        assert_eq!(
            state(projects(disabled)),
            [("stalled".to_owned(), false, false)]
        );
        assert_eq!(
            state(projects(listed)),
            [
                ("healthy".to_owned(), true, true),
                ("stalled".to_owned(), false, false)
            ]
        );
    }

    #[test]
    fn a_check_its_caller_gave_up_on_keeps_its_permit() {
        let fixture = Fixture::new();
        let healthy = fixture.mkdir("healthy");
        let stalled = fixture.mkdir("stalled");
        let directories = slow_directories(SHORT, 1);

        fixture.runtime.block_on(async {
            assert!(directories.check(stalled).await.is_none());
            // The only permit is still with the thread that is stuck.
            assert!(directories.check(healthy.clone()).await.is_none());
            tokio::time::sleep(STALL).await;
            assert!(directories.check(healthy).await.is_some());
        });
    }

    #[test]
    fn database_failures_keep_their_cause() {
        let mut fixture = Fixture::new();
        // Children first, so no foreign key objects.
        let drop_all = "DROP TABLE message_mappings; DROP TABLE executions; \
                        DROP TABLE sessions; DROP TABLE projects;";
        let dropped = fixture
            .database
            .run(move |db| db.connection().execute_batch(drop_all));
        fixture.runtime.block_on(dropped).unwrap().unwrap();

        let message = error(fixture.send(ProjectRequest::List));

        assert!(message.contains("database error: "), "{message}");
        assert!(message.contains("no such table"), "{message}");
    }
}
