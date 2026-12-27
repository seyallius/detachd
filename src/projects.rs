//! The project registry: what the daemon does for each project request.
//!
//! Everything here touches the filesystem or the database, so it runs on the
//! database thread.
//!
//! shortcut: a hung network mount under one project stalls all database work and
//! delays shutdown; move the filesystem checks off this thread once agent events
//! depend on it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::adapters::persistence::{Database, ProjectStoreError};
use crate::domain::{AbsolutePath, Access, DomainError, Project, ProjectId, ProjectName, access};
use crate::ipc::{ProjectInfo, ProjectRequest, Reply};
use crate::service::with_causes;

#[derive(Debug, thiserror::Error)]
enum ProjectError {
    #[error("the path {} is not absolute", .0.display())]
    Relative(PathBuf),
    #[error("cannot use {} as a directory", .path.display())]
    Directory { path: PathBuf, source: io::Error },
    #[error("cannot derive a project name from {}; choose one with --name", .0.display())]
    NoDefaultName(PathBuf),
    #[error(transparent)]
    Name(#[from] DomainError),
    #[error(transparent)]
    Store(#[from] ProjectStoreError),
}

/// Carries out one request. Failures become [`Reply::Error`] with their causes.
pub(crate) fn handle(database: &mut Database, request: ProjectRequest) -> Reply {
    match execute(database, request) {
        Ok(projects) => Reply::Projects(projects.into_iter().map(info).collect()),
        Err(error) => Reply::Error(with_causes(&error)),
    }
}

/// The projects a request concerns: all of them for `List`, none for a `Which`
/// that matches nothing, otherwise exactly one.
fn execute(database: &mut Database, request: ProjectRequest) -> Result<Vec<Project>, ProjectError> {
    let project = match request {
        ProjectRequest::List => return Ok(database.projects()?),
        ProjectRequest::Which { path } => {
            let dir = canonical_directory(Path::new(&path))?;
            return Ok(match access(database.projects()?, &dir) {
                Access::Allowed(project) | Access::Disabled(project) => vec![project],
                Access::Unregistered => Vec::new(),
            });
        }
        ProjectRequest::Add { path, name } => add(database, Path::new(&path), name)?,
        ProjectRequest::Info { name } => database.project(&ProjectName::new(name)?)?,
        ProjectRequest::Rename { name, new_name } => {
            database.rename_project(&ProjectName::new(name)?, ProjectName::new(new_name)?)?
        }
        ProjectRequest::SetEnabled { name, enabled } => {
            database.set_project_enabled(&ProjectName::new(name)?, enabled)?
        }
        ProjectRequest::Remove { name } => database.remove_project(&ProjectName::new(name)?)?,
    };
    Ok(vec![project])
}

fn add(
    database: &mut Database,
    path: &Path,
    name: Option<String>,
) -> Result<Project, ProjectError> {
    let path = canonical_directory(path)?;
    let name = match name {
        Some(name) => ProjectName::new(name)?,
        None => default_name(path.as_path())?,
    };
    let project = Project {
        id: ProjectId::random(),
        name,
        path,
        enabled: true,
    };
    database.add_project(&project)?;
    Ok(project)
}

/// The directory's own name, if it is already a valid project name. It is never
/// altered to fit: a surprising name is worse than being asked for one.
fn default_name(path: &Path) -> Result<ProjectName, ProjectError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| ProjectName::new(name).ok())
        .ok_or_else(|| ProjectError::NoDefaultName(path.to_owned()))
}

/// The canonical form of an existing, readable directory, with every symlink
/// resolved. Only absolute input is accepted: the daemon's working directory
/// means nothing to a client.
fn canonical_directory(path: &Path) -> Result<AbsolutePath, ProjectError> {
    if !path.is_absolute() {
        return Err(ProjectError::Relative(path.to_owned()));
    }
    let unusable = |source| ProjectError::Directory {
        path: path.to_owned(),
        source,
    };
    let canonical = fs::canonicalize(path).map_err(unusable)?;
    // Fails for anything that is not a directory we can list.
    fs::read_dir(&canonical).map_err(unusable)?;
    Ok(AbsolutePath::new(canonical)?)
}

/// Whether the registered directory is still there and still resolves to
/// itself, rather than having been replaced by a symlink elsewhere.
fn is_available(project: &Project) -> bool {
    canonical_directory(project.path.as_path()).is_ok_and(|found| found == project.path)
}

fn info(project: Project) -> ProjectInfo {
    ProjectInfo {
        available: is_available(&project),
        name: project.name.as_str().to_owned(),
        path: project.path.as_path().as_os_str().to_owned(),
        enabled: project.enabled,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    use super::*;

    /// A database and a scratch tree whose root is already canonical.
    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        database: Database,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let database = Database::open(&root.join("detachd.db")).unwrap();
            Self {
                _dir: dir,
                root,
                database,
            }
        }

        fn mkdir(&self, relative: &str) -> PathBuf {
            let path = self.root.join(relative);
            fs::create_dir_all(&path).unwrap();
            path
        }

        fn send(&mut self, request: ProjectRequest) -> Reply {
            handle(&mut self.database, request)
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
    fn database_failures_keep_their_cause() {
        let mut fixture = Fixture::new();
        // Children first, so no foreign key objects.
        let drop_all = "DROP TABLE message_mappings; DROP TABLE executions; \
                        DROP TABLE sessions; DROP TABLE projects;";
        fixture
            .database
            .connection()
            .execute_batch(drop_all)
            .unwrap();

        let message = error(fixture.send(ProjectRequest::List));

        assert!(message.contains("database error: "), "{message}");
        assert!(message.contains("no such table"), "{message}");
    }
}
