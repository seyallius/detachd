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

#[cfg(test)]
mod tests {
    use super::*;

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
