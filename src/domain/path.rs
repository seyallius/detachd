use std::path::{Component, Path, PathBuf};

use super::DomainError;

/// An absolute path in canonical form: no `.` or `..` components, no trailing
/// or repeated separators.
///
/// This type checks form only and performs no I/O. Callers obtain the value
/// from `std::fs::canonicalize`, which also resolves symlinks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AbsolutePath(PathBuf);

impl AbsolutePath {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, DomainError> {
        let path = path.into();
        // `components()` silently drops `.` and repeated separators, so the
        // rebuilt path must match the input byte for byte.
        let rebuilt: PathBuf = path.components().collect();
        let plain = path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
        if path.is_absolute() && plain && rebuilt.as_os_str() == path.as_os_str() {
            Ok(Self(path))
        } else {
            Err(DomainError::NotCanonicalPath)
        }
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_absolute_paths() {
        for path in ["/", "/a", "/a/b", "/home/u/my project"] {
            assert!(AbsolutePath::new(path).is_ok(), "{path}");
        }
    }

    #[test]
    fn rejects_everything_else() {
        rejected(&["", "a", "a/b", "./a"]);
        rejected(&["/a/./b", "/a/../b", "/a/b/"]);
        rejected(&["//a", "/a//b"]);
    }

    fn rejected(paths: &[&str]) {
        for path in paths {
            let result = AbsolutePath::new(*path);
            assert_eq!(result, Err(DomainError::NotCanonicalPath), "{path}");
        }
    }

    #[test]
    fn exposes_the_original_path() {
        let path = AbsolutePath::new("/a/b").unwrap();
        assert_eq!(path.as_path(), Path::new("/a/b"));
    }
}
