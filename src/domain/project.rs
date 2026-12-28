use std::fmt;
use std::str::FromStr;

use super::{AbsolutePath, DomainError, ProjectId};

/// A short, unique, human-facing project handle used in CLI arguments and bot
/// commands: 1-64 ASCII letters, digits, `-`, `_` or `.`, starting with a
/// letter or digit. Uniqueness is enforced by persistence.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProjectName(String);

impl ProjectName {
    pub const MAX_LEN: usize = 64;

    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        const WHAT: &str = "project name";
        let value = value.into();
        if value.is_empty() {
            return Err(DomainError::Empty { what: WHAT });
        }
        if value.len() > Self::MAX_LEN {
            return Err(DomainError::TooLong {
                what: WHAT,
                max: Self::MAX_LEN,
            });
        }
        let invalid = value
            .chars()
            .enumerate()
            .find(|&(index, c)| !is_allowed(index, c));
        match invalid {
            Some((_, found)) => Err(DomainError::InvalidCharacter { what: WHAT, found }),
            None => Ok(Self(value)),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_allowed(index: usize, c: char) -> bool {
    c.is_ascii_alphanumeric() || (index > 0 && matches!(c, '-' | '_' | '.'))
}

impl fmt::Display for ProjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ProjectName {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

/// An explicitly authorized directory in which agents may be run remotely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: ProjectId,
    pub name: ProjectName,
    pub path: AbsolutePath,
    pub enabled: bool,
}

/// Whether a directory may be used for remote work, and on whose authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    Allowed(Project),
    /// The project that owns the directory is disabled.
    Disabled(Project),
    Unregistered,
}

/// Decides access to `dir` from the registered `projects`.
///
/// The deepest project that is `dir` or one of its ancestors owns it, matched
/// component by component. Only the owner's `enabled` flag counts: a disabled
/// nested project never falls back to an enabled parent.
///
/// `dir` must already be canonical, with symlinks resolved.
pub fn access(projects: impl IntoIterator<Item = Project>, dir: &AbsolutePath) -> Access {
    let owner = projects
        .into_iter()
        .filter(|project| dir.as_path().starts_with(project.path.as_path()))
        .max_by_key(|project| project.path.as_path().components().count());
    match owner {
        Some(project) if project.enabled => Access::Allowed(project),
        Some(project) => Access::Disabled(project),
        None => Access::Unregistered,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(path: &str, enabled: bool) -> Project {
        Project {
            id: ProjectId::random(),
            name: ProjectName::new("p").unwrap(),
            path: AbsolutePath::new(path).unwrap(),
            enabled,
        }
    }

    fn access_to(projects: &[Project], dir: &str) -> Access {
        access(projects.to_vec(), &AbsolutePath::new(dir).unwrap())
    }

    #[test]
    fn a_project_covers_itself_and_its_descendants_only() {
        let app = project("/w/app", true);
        let projects = [app.clone()];

        for dir in ["/w/app", "/w/app/src/deep"] {
            assert_eq!(
                access_to(&projects, dir),
                Access::Allowed(app.clone()),
                "{dir}"
            );
        }
        // A shared string prefix is not an ancestor.
        for dir in ["/w/app2", "/w/ap", "/w", "/other"] {
            assert_eq!(access_to(&projects, dir), Access::Unregistered, "{dir}");
        }
    }

    #[test]
    fn the_most_specific_project_wins_in_either_order() {
        let outer = project("/w", true);
        let inner = project("/w/app", true);

        for projects in [
            [outer.clone(), inner.clone()],
            [inner.clone(), outer.clone()],
        ] {
            let owner = access_to(&projects, "/w/app/src");
            assert_eq!(owner, Access::Allowed(inner.clone()));
            let sibling = access_to(&projects, "/w/other");
            assert_eq!(sibling, Access::Allowed(outer.clone()));
        }
    }

    #[test]
    fn a_disabled_nested_project_does_not_fall_back_to_its_parent() {
        let outer = project("/w", true);
        let inner = project("/w/private", false);
        let projects = [outer, inner.clone()];

        let decision = access_to(&projects, "/w/private/src");

        assert_eq!(decision, Access::Disabled(inner));
    }

    #[test]
    fn nothing_registered_allows_nothing() {
        assert_eq!(access_to(&[], "/"), Access::Unregistered);
    }

    #[test]
    fn accepts_typical_names() {
        for name in ["detachd", "my-app", "app_2", "v1.2", "A", "7zip"] {
            assert_eq!(ProjectName::new(name).unwrap().as_str(), name);
        }
        assert!(ProjectName::new("a".repeat(ProjectName::MAX_LEN)).is_ok());
    }

    #[test]
    fn rejects_empty_and_oversized_names() {
        let empty = DomainError::Empty {
            what: "project name",
        };
        assert_eq!(ProjectName::new(""), Err(empty));
        assert!(matches!(
            ProjectName::new("a".repeat(ProjectName::MAX_LEN + 1)),
            Err(DomainError::TooLong { .. })
        ));
    }

    #[test]
    fn rejects_names_unsafe_for_commands_and_paths() {
        let cases = [
            ("has space", ' '),
            ("semi;colon", ';'),
            ("a/b", '/'),
            ("$(x)", '$'),
            ("-flag", '-'),
            (".hidden", '.'),
            ("caf\u{e9}", '\u{e9}'),
        ];
        for (name, found) in cases {
            let expected = DomainError::InvalidCharacter {
                what: "project name",
                found,
            };
            assert_eq!(ProjectName::new(name), Err(expected), "{name}");
        }
    }
}
