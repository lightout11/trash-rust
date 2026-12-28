//! A single trash directory (`$trash`) and the items in it.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use chrono::{Local, NaiveDateTime, Timelike};

use crate::error::{Context, Error, Result};
use crate::info::{EXTENSION, TrashInfo};
use crate::sys;

/// The longest file name most Unix file systems accept, in bytes.
const NAME_MAX: usize = 255;

/// Which of the locations defined by the specification a trash directory is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrashKind {
    /// `$XDG_DATA_HOME/Trash`.
    Home,
    /// `$topdir/.Trash/$uid`, method (1).
    SharedTopdir,
    /// `$topdir/.Trash-$uid`, method (2).
    UserTopdir,
}

/// A trash directory, holding `files/` and `info/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashDir {
    root: PathBuf,
    base: PathBuf,
    kind: TrashKind,
}

impl TrashDir {
    /// `root` is the trash directory itself. `base` is the directory relative
    /// paths in its info files start from: `$XDG_DATA_HOME` for the home
    /// trash, `$topdir` for the others.
    pub fn new(root: impl Into<PathBuf>, base: impl Into<PathBuf>, kind: TrashKind) -> Self {
        TrashDir {
            root: root.into(),
            base: base.into(),
            kind,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    pub fn kind(&self) -> TrashKind {
        self.kind
    }

    pub fn files_dir(&self) -> PathBuf {
        self.root.join("files")
    }

    pub fn info_dir(&self) -> PathBuf {
        self.root.join("info")
    }

    pub(crate) fn info_path(&self, name: &OsStr) -> PathBuf {
        let mut file_name = name.to_os_string();
        file_name.push(EXTENSION);
        self.info_dir().join(file_name)
    }

    /// Creates the trash directory and its `files` and `info` directories if
    /// they are missing, readable by the user only.
    pub fn create(&self) -> Result<()> {
        if self.kind == TrashKind::Home {
            fs::create_dir_all(&self.base).at(&self.base)?;
        }
        for dir in [self.root.clone(), self.files_dir(), self.info_dir()] {
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
                Err(e) => return Err(e).at(&dir),
            }
        }
        Ok(())
    }

    /// The `Path=` value for an item trashed from `path`: absolute in the home
    /// trash, relative to `$topdir` in the others.
    fn stored_path(&self, path: &Path) -> PathBuf {
        match self.kind {
            TrashKind::Home => path.to_path_buf(),
            _ => path.strip_prefix(&self.base).unwrap_or(path).to_path_buf(),
        }
    }

    /// Resolves a stored `Path=` value to an absolute path. The specification
    /// forbids `..` directories in it, so a path with one is refused: it could
    /// restore the item outside the directory it seems to belong to.
    fn resolve(&self, stored: &Path) -> Result<PathBuf, String> {
        if stored.components().any(|c| c == Component::ParentDir) {
            return Err(format!(
                "the Path key has a \"..\" directory: {}",
                stored.display()
            ));
        }
        Ok(if stored.is_absolute() {
            stored.to_path_buf()
        } else {
            self.base.join(stored)
        })
    }

    /// Moves `path` into this trash directory. `path` must be absolute and on
    /// the same file system; this does no other checks (see
    /// [`Trash::put`](crate::Trash::put) for those).
    ///
    /// The info file is created first, with `O_EXCL`, so that two processes
    /// trashing files of the same name never pick the same name.
    pub fn put(&self, path: &Path) -> Result<TrashedItem> {
        let name = path
            .file_name()
            .ok_or_else(|| Error::InvalidName(path.to_path_buf()))?;
        self.create()?;

        let date = Local::now()
            .naive_local()
            .with_nanosecond(0)
            .expect("0 is a valid nanosecond");
        let contents = TrashInfo::new(self.stored_path(path), date).to_contents();

        for n in 1..=u32::MAX {
            let candidate = candidate_name(name, n);
            let info_path = self.info_path(&candidate);
            let mut file = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&info_path)
            {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).at(&info_path),
            };
            if let Err(e) = file
                .write_all(contents.as_bytes())
                .and_then(|()| file.sync_all())
            {
                let _ = fs::remove_file(&info_path);
                return Err(e).at(&info_path);
            }
            drop(file);

            let target = self.files_dir().join(&candidate);
            match sys::rename_noreplace(path, &target) {
                Ok(()) => {
                    return Ok(TrashedItem {
                        trash: self.clone(),
                        name: candidate,
                        original_path: path.to_path_buf(),
                        deletion_date: Some(date),
                    });
                }
                Err(e) => {
                    let _ = fs::remove_file(&info_path);
                    match e.kind() {
                        // A file without an info file is in the way: try the next name.
                        io::ErrorKind::AlreadyExists => continue,
                        _ if sys::is_cross_device(&e) => {
                            return Err(Error::CrossDevice(path.to_path_buf()));
                        }
                        _ => return Err(e).at(path),
                    }
                }
            }
        }
        Err(Error::Exists(self.files_dir().join(name)))
    }

    /// Lists the items in this trash directory, and what is wrong with it.
    pub fn list(&self) -> Result<Listing> {
        let mut listing = Listing::default();
        let mut named = HashSet::new();

        let info_dir = self.info_dir();
        match fs::read_dir(&info_dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).at(&info_dir),
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.at(&info_dir)?;
                    let file_name = entry.file_name();
                    let Some(name) = file_name.as_bytes().strip_suffix(EXTENSION.as_bytes()) else {
                        continue;
                    };
                    if name.is_empty() {
                        continue;
                    }
                    let name = OsStr::from_bytes(name).to_os_string();
                    named.insert(name.clone());

                    let info_path = entry.path();
                    let resolved = read_info(&info_path)
                        .and_then(|info| Ok((self.resolve(&info.path)?, info.deletion_date)));
                    let (original_path, deletion_date) = match resolved {
                        Ok(resolved) => resolved,
                        Err(reason) => {
                            listing.problems.push(Problem::InvalidInfo {
                                info: info_path,
                                reason,
                            });
                            continue;
                        }
                    };
                    if fs::symlink_metadata(self.files_dir().join(&name)).is_err() {
                        listing.problems.push(Problem::MissingFile {
                            info: info_path,
                            original_path,
                        });
                        continue;
                    }
                    listing.items.push(TrashedItem {
                        trash: self.clone(),
                        name,
                        original_path,
                        deletion_date,
                    });
                }
            }
        }

        let files_dir = self.files_dir();
        match fs::read_dir(&files_dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).at(&files_dir),
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.at(&files_dir)?;
                    if !named.contains(&entry.file_name()) {
                        listing
                            .problems
                            .push(Problem::MissingInfo { file: entry.path() });
                    }
                }
            }
        }
        Ok(listing)
    }
}

fn read_info(path: &Path) -> Result<TrashInfo, String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    TrashInfo::parse(&String::from_utf8_lossy(&bytes))
}

/// The name to try for the `n`th attempt at trashing a file called `name`:
/// `name` itself, then `stem.2.ext`, `stem.3.ext`, … The stem is shortened
/// if needed so that the info file's name still fits in `NAME_MAX`.
fn candidate_name(name: &OsStr, n: u32) -> OsString {
    let bytes = name.as_bytes();
    let (stem, ext) = match bytes.iter().rposition(|&b| b == b'.') {
        Some(i) if i > 0 && bytes.len() - i <= 32 => bytes.split_at(i),
        _ => (bytes, &b""[..]),
    };
    let counter = if n == 1 {
        String::new()
    } else {
        format!(".{n}")
    };
    let room = (NAME_MAX - EXTENSION.len()).saturating_sub(counter.len() + ext.len());

    let mut out = truncate(stem, room).to_vec();
    out.extend_from_slice(counter.as_bytes());
    out.extend_from_slice(ext);
    OsStr::from_bytes(&out).to_os_string()
}

/// Cuts `bytes` to at most `max` bytes, on a character boundary if it is UTF-8.
fn truncate(bytes: &[u8], max: usize) -> &[u8] {
    if bytes.len() <= max {
        return bytes;
    }
    let mut end = max;
    if let Ok(s) = std::str::from_utf8(bytes) {
        while !s.is_char_boundary(end) {
            end -= 1;
        }
    }
    &bytes[..end]
}

/// An item in a trash directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashedItem {
    /// The trash directory holding it.
    pub trash: TrashDir,
    /// Its name in `$trash/files`. Never use this as the original name.
    pub name: OsString,
    /// Where it was before it was trashed.
    pub original_path: PathBuf,
    pub deletion_date: Option<NaiveDateTime>,
}

impl TrashedItem {
    /// Where the item is now, in `$trash/files`.
    pub fn files_path(&self) -> PathBuf {
        self.trash.files_dir().join(&self.name)
    }

    pub fn info_path(&self) -> PathBuf {
        self.trash.info_path(&self.name)
    }

    /// Moves the item back to its original location, creating missing
    /// parent directories. Fails if something already exists there.
    pub fn restore(&self) -> Result<PathBuf> {
        self.restore_to(&self.original_path)?;
        Ok(self.original_path.clone())
    }

    /// Moves the item out of the trash to `dest`. Fails if `dest` exists.
    pub fn restore_to(&self, dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).at(parent)?;
        }
        match sys::rename_noreplace(&self.files_path(), dest) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(Error::Exists(dest.to_path_buf()));
            }
            Err(e) if sys::is_cross_device(&e) => {
                return Err(Error::CrossDevice(dest.to_path_buf()));
            }
            Err(e) => return Err(e).at(dest),
        }
        let info_path = self.info_path();
        fs::remove_file(&info_path).at(&info_path)
    }

    /// Permanently deletes the item: first the file, then its info file, so
    /// that a failure never leaves a file without its info file.
    pub fn erase(&self) -> Result<()> {
        erase_path(&self.files_path())?;
        let info_path = self.info_path();
        match fs::remove_file(&info_path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e).at(&info_path),
            _ => Ok(()),
        }
    }
}

/// Removes a file, or a directory and everything in it. Directories the user
/// owns but cannot write to (a trashed read-only tree) are made writable first.
pub(crate) fn erase_path(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).at(path),
    };
    if !meta.is_dir() {
        return fs::remove_file(path).at(path);
    }
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            make_dirs_writable(path);
            fs::remove_dir_all(path).at(path)
        }
        other => other.at(path),
    }
}

fn make_dirs_writable(dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700));
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            make_dirs_writable(&entry.path());
        }
    }
}

/// The items found in one or more trash directories.
#[derive(Debug, Default)]
pub struct Listing {
    pub items: Vec<TrashedItem>,
    pub problems: Vec<Problem>,
}

impl Listing {
    pub(crate) fn extend(&mut self, other: Listing) {
        self.items.extend(other.items);
        self.problems.extend(other.problems);
    }
}

/// Something found while listing that is not a normal trashed item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// A file in `$trash/files` with no info file. The specification calls
    /// this an emergency: its original location is unknown.
    MissingInfo { file: PathBuf },
    /// An info file whose item is gone from `$trash/files`.
    MissingFile {
        info: PathBuf,
        original_path: PathBuf,
    },
    /// An info file that cannot be read or parsed.
    InvalidInfo { info: PathBuf, reason: String },
    /// A trash directory that cannot be used or read.
    Unusable { reason: String },
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::MissingInfo { file } => write!(
                f,
                "{}: in the trash with no info file; its original location is unknown",
                file.display()
            ),
            Problem::MissingFile {
                info,
                original_path,
            } => write!(
                f,
                "{}: info file for {} whose trashed file is missing",
                info.display(),
                original_path.display()
            ),
            Problem::InvalidInfo { info, reason } => {
                write!(f, "{}: invalid info file: {reason}", info.display())
            }
            Problem::Unusable { reason } => f.write_str(reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(n: &str, i: u32) -> String {
        candidate_name(OsStr::new(n), i)
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn candidate_names() {
        assert_eq!(name("report.pdf", 1), "report.pdf");
        assert_eq!(name("report.pdf", 2), "report.2.pdf");
        assert_eq!(name("archive.tar.gz", 3), "archive.tar.3.gz");
        assert_eq!(name(".bashrc", 2), ".bashrc.2");
        assert_eq!(name("noext", 10), "noext.10");
    }

    #[test]
    fn candidate_names_fit_with_the_info_extension() {
        let long = "é".repeat(200) + ".txt";
        for i in [1, 2, 12345] {
            let c = candidate_name(OsStr::new(&long), i);
            assert!(c.len() + EXTENSION.len() <= NAME_MAX);
            assert!(c.to_str().unwrap().ends_with(".txt"));
        }
    }
}
