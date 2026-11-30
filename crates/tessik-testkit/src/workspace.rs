//! Temporary Workspace trees for process tests.

use std::io;
use std::path::{Component, Path, PathBuf};

use tempfile::TempDir;

use crate::TestkitError;

/// A temporary Workspace root whose files tests create and read.
#[derive(Debug)]
pub struct Workspace {
    root: TempDir,
}

impl Workspace {
    /// Creates an empty temporary Workspace.
    pub fn new() -> Result<Self, TestkitError> {
        Ok(Self {
            root: TempDir::new()?,
        })
    }

    /// Root directory of the Workspace.
    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// Writes `contents` to `relative`, creating parent directories.
    pub fn write(
        &self,
        relative: impl AsRef<Path>,
        contents: impl AsRef<[u8]>,
    ) -> Result<PathBuf, TestkitError> {
        let path = self.resolve(relative.as_ref())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, contents)?;
        Ok(path)
    }

    /// Reads `relative` as UTF-8.
    pub fn read(&self, relative: impl AsRef<Path>) -> Result<String, TestkitError> {
        Ok(std::fs::read_to_string(self.resolve(relative.as_ref())?)?)
    }

    /// Returns whether `relative` exists inside the Workspace.
    pub fn exists(&self, relative: impl AsRef<Path>) -> bool {
        self.resolve(relative.as_ref())
            .is_ok_and(|path| path.exists())
    }

    /// Joins `relative` under the Workspace root, rejecting paths that escape it.
    fn resolve(&self, relative: &Path) -> Result<PathBuf, TestkitError> {
        let escapes = relative.is_absolute()
            || relative.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            });
        if escapes {
            return Err(invalid_path(relative));
        }
        Ok(self.root.path().join(relative))
    }
}

/// The error for a path that would leave the Workspace root.
fn invalid_path(relative: &Path) -> TestkitError {
    TestkitError::Io(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "Workspace path `{}` escapes the Workspace root",
            relative.display()
        ),
    ))
}
