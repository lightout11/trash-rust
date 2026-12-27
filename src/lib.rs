//! An implementation of the [FreeDesktop.org Trash Specification 1.0][spec].
//!
//! [`Trash`] picks the right trash directory for a file and lists every trash
//! directory the user has; [`TrashDir`] works on one of them.
//!
//! What this implementation does where the specification leaves a choice:
//!
//! - Files on the same file system as the home trash go to the home trash.
//! - Files elsewhere go to `$topdir/.Trash/$uid` if `$topdir/.Trash` exists
//!   and passes the checks, else to `$topdir/.Trash-$uid`. If neither can be
//!   used the file is **not** trashed, and [`Error::NoTrashDir`] says so; it
//!   is never copied across file systems and never deleted.
//! - Listing shows items from the home trash and from both kinds of top
//!   directory trash on every mounted file system.
//!
//! [spec]: https://specifications.freedesktop.org/trash/latest/

mod dirsizes;
mod encoding;
mod error;
mod info;
mod mounts;
mod sys;
mod trash_dir;

use std::collections::HashSet;
use std::env;
use std::fs::{self, DirBuilder, Metadata};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

pub use dirsizes::{disk_usage, trash_size};
pub use encoding::{decode, encode_name, encode_path};
pub use error::{Error, Result};
pub use info::TrashInfo;
pub use trash_dir::{Listing, Problem, TrashDir, TrashKind, TrashedItem};

use error::Context;

const STICKY_BIT: u32 = 0o1000;

/// The current user's view of the trash: the home trash plus the trash
/// directories at the top of other file systems.
#[derive(Debug, Clone)]
pub struct Trash {
    uid: u32,
    home: TrashDir,
}

/// The result of trashing one file.
#[derive(Debug)]
pub struct Put {
    pub item: TrashedItem,
    /// Problems found on the way that did not stop the file being trashed,
    /// such as a `$topdir/.Trash` that failed the checks. The specification
    /// asks that these be reported.
    pub warnings: Vec<String>,
}

impl Trash {
    /// The trash of the current user, with the home trash at
    /// `$XDG_DATA_HOME/Trash` (by default `~/.local/share/Trash`).
    pub fn new() -> Result<Self> {
        Ok(Self::with_data_home(data_home()?))
    }

    /// Like [`Trash::new`], with the home trash in `data_home/Trash`.
    pub fn with_data_home(data_home: impl Into<PathBuf>) -> Self {
        let data_home = data_home.into();
        Trash {
            uid: sys::uid(),
            home: TrashDir::new(data_home.join("Trash"), data_home, TrashKind::Home),
        }
    }

    pub fn home(&self) -> &TrashDir {
        &self.home
    }

    /// Moves `path` to the trash. A symbolic link is trashed itself, not
    /// what it points to.
    pub fn put(&self, path: impl AsRef<Path>) -> Result<Put> {
        let path = absolute(path.as_ref())?;
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Error::NotFound(path)),
            Err(e) => return Err(e).at(&path),
        };
        check_deletable(&path, &meta)?;

        let (trash, warnings) = self.trash_dir_for(&path, &meta)?;
        for root in [trash.root().to_path_buf(), self.home.root().to_path_buf()] {
            let root = fs::canonicalize(&root).unwrap_or(root);
            if path.starts_with(&root) {
                return Err(Error::InsideTrash(path));
            }
            if root.starts_with(&path) {
                return Err(Error::ContainsTrash(path));
            }
        }
        Ok(Put {
            item: trash.put(&path)?,
            warnings,
        })
    }

    /// The trash directory a file should go to, following the rules in
    /// "Trash directories" of the specification, creating it if needed.
    fn trash_dir_for(&self, path: &Path, meta: &Metadata) -> Result<(TrashDir, Vec<String>)> {
        if meta.dev() == self.home_device()? {
            return Ok((self.home.clone(), Vec::new()));
        }
        let topdir = mounts::topdir(path, meta.dev())?;
        if topdir == path {
            return Err(Error::MountPoint(path.to_path_buf()));
        }

        let mut warnings = Vec::new();
        // Method (1): $topdir/.Trash/$uid. Any failure falls back to (2).
        match shared_trash(&topdir) {
            Shared::Valid(shared) => {
                if let Ok(root) = own_dir(&shared.join(self.uid.to_string()), self.uid, true) {
                    return Ok((
                        TrashDir::new(root, topdir, TrashKind::SharedTopdir),
                        warnings,
                    ));
                }
            }
            Shared::Invalid(reason) => warnings.push(reason),
            Shared::Absent => {}
        }
        // Method (2): $topdir/.Trash-$uid.
        match own_dir(&topdir.join(format!(".Trash-{}", self.uid)), self.uid, true) {
            Ok(root) => Ok((TrashDir::new(root, topdir, TrashKind::UserTopdir), warnings)),
            Err(_) => Err(Error::NoTrashDir(path.to_path_buf())),
        }
    }

    /// The device of the home trash, or of its closest existing ancestor.
    fn home_device(&self) -> Result<u64> {
        let mut dir = self.home.root();
        loop {
            match fs::metadata(dir) {
                Ok(meta) => return Ok(meta.dev()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => match dir.parent() {
                    Some(parent) => dir = parent,
                    None => return Err(e).at(dir),
                },
                Err(e) => return Err(e).at(dir),
            }
        }
    }

    /// Every trash directory of this user that exists now: the home trash
    /// first, then those at the top of mounted file systems. The second
    /// value holds reasons some could not be used.
    pub fn trash_dirs(&self) -> (Vec<TrashDir>, Vec<String>) {
        let mut dirs = vec![self.home.clone()];
        let mut warnings = Vec::new();
        let mut seen = HashSet::new();
        seen.insert(canonical(self.home.root()));

        for topdir in mounts::mount_points() {
            let mut found = Vec::new();
            let shared_uid = topdir.join(".Trash").join(self.uid.to_string());
            match shared_trash(&topdir) {
                Shared::Valid(_) => {
                    if own_dir(&shared_uid, self.uid, false).is_ok() {
                        found.push((shared_uid, TrashKind::SharedTopdir));
                    }
                }
                // Only worth reporting if this user has trashed files there.
                Shared::Invalid(reason) if fs::symlink_metadata(&shared_uid).is_ok() => {
                    warnings.push(reason)
                }
                _ => {}
            }
            let user = topdir.join(format!(".Trash-{}", self.uid));
            if own_dir(&user, self.uid, false).is_ok() {
                found.push((user, TrashKind::UserTopdir));
            }
            for (root, kind) in found {
                if seen.insert(canonical(&root)) {
                    dirs.push(TrashDir::new(root, topdir.clone(), kind));
                }
            }
        }
        (dirs, warnings)
    }

    /// Lists the items in all of this user's trash directories.
    pub fn list(&self) -> Listing {
        let (dirs, warnings) = self.trash_dirs();
        let mut listing = Listing::default();
        listing.problems.extend(
            warnings
                .into_iter()
                .map(|reason| Problem::Unusable { reason }),
        );
        for dir in dirs {
            match dir.list() {
                Ok(found) => listing.extend(found),
                Err(e) => listing.problems.push(Problem::Unusable {
                    reason: e.to_string(),
                }),
            }
        }
        listing
    }

    /// The total size in bytes of all of this user's trash directories,
    /// updating each one's `directorysizes` cache.
    pub fn size(&self) -> Result<u64> {
        let (dirs, _) = self.trash_dirs();
        dirs.iter().map(trash_size).sum()
    }
}

/// `$XDG_DATA_HOME`, or `$HOME/.local/share` if it is unset, empty or relative.
pub fn data_home() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("XDG_DATA_HOME").map(PathBuf::from)
        && dir.is_absolute()
    {
        return Ok(dir);
    }
    match env::var_os("HOME") {
        Some(home) if !home.is_empty() => Ok(PathBuf::from(home).join(".local/share")),
        _ => Err(Error::NoHome),
    }
}

/// Makes `path` absolute, resolving symbolic links in its parent but not in
/// its last component.
fn absolute(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| Error::InvalidName(path.to_path_buf()))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    match fs::canonicalize(parent) {
        Ok(parent) => Ok(parent.join(name)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Error::NotFound(path.to_path_buf())),
        Err(e) => Err(e).at(parent),
    }
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Checks that the user could delete `path`, as the specification
/// recommends before trashing it.
fn check_deletable(path: &Path, meta: &Metadata) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::InvalidName(path.to_path_buf()))?;
    if !sys::can_modify_dir(parent) {
        return Err(Error::PermissionDenied(path.to_path_buf()));
    }
    let parent_meta = fs::metadata(parent).at(parent)?;
    let uid = sys::uid();
    if parent_meta.mode() & STICKY_BIT != 0
        && uid != 0
        && meta.uid() != uid
        && parent_meta.uid() != uid
    {
        return Err(Error::PermissionDenied(path.to_path_buf()));
    }
    Ok(())
}

enum Shared {
    Absent,
    Invalid(String),
    Valid(PathBuf),
}

/// Checks `$topdir/.Trash`: it must be a real directory with the sticky bit.
fn shared_trash(topdir: &Path) -> Shared {
    let dir = topdir.join(".Trash");
    let Ok(meta) = fs::symlink_metadata(&dir) else {
        return Shared::Absent;
    };
    let problem = if meta.file_type().is_symlink() {
        "is a symbolic link"
    } else if !meta.is_dir() {
        "is not a directory"
    } else if meta.mode() & STICKY_BIT == 0 {
        "does not have the sticky bit set"
    } else {
        return Shared::Valid(dir);
    };
    Shared::Invalid(format!(
        "{}: {problem}, so it is not used as a trash directory",
        dir.display()
    ))
}

/// Checks that `dir` is a real directory owned by `uid`, first creating it
/// with mode 0700 if `create` is set.
fn own_dir(dir: &Path, uid: u32, create: bool) -> io::Result<PathBuf> {
    if create {
        match DirBuilder::new().mode(0o700).create(dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid {
        return Err(io::Error::other("not a directory owned by the user"));
    }
    Ok(dir.to_path_buf())
}
