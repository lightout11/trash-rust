use std::io;
use std::path::{Path, PathBuf};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: no such file or directory", .0.display())]
    NotFound(PathBuf),
    #[error("{}: not a file name that can be trashed", .0.display())]
    InvalidName(PathBuf),
    #[error("{}: permission denied", .0.display())]
    PermissionDenied(PathBuf),
    #[error("{}: is in a trash directory", .0.display())]
    InsideTrash(PathBuf),
    #[error("{}: contains a trash directory", .0.display())]
    ContainsTrash(PathBuf),
    #[error("{}: is a mount point", .0.display())]
    MountPoint(PathBuf),
    #[error("{}: no usable trash directory on its file system; not trashed", .0.display())]
    NoTrashDir(PathBuf),
    #[error("{}: is on another file system than its trash directory", .0.display())]
    CrossDevice(PathBuf),
    #[error("{}: already exists", .0.display())]
    Exists(PathBuf),
    #[error("cannot find the home directory: HOME is not set")]
    NoHome,
}

/// Attaches the path an I/O error happened on.
pub(crate) trait Context<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> Context<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}
