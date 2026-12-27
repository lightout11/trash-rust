//! The `$trash/directorysizes` cache and trash size calculation.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::encoding;
use crate::error::{Context, Result};
use crate::trash_dir::TrashDir;

pub const FILE_NAME: &str = "directorysizes";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Disk usage in bytes, as `du -B1` counts it.
    pub size: u64,
    /// Modification time of the item's info file, in seconds since the Epoch.
    pub mtime: i64,
}

/// Reads a `directorysizes` file. Malformed lines are skipped: it is a cache.
pub fn load(path: &Path) -> HashMap<OsString, Entry> {
    let Ok(bytes) = fs::read(path) else {
        return HashMap::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, ' ');
            let size = fields.next()?.parse().ok()?;
            let mtime = fields.next()?.parse().ok()?;
            let name = encoding::decode(fields.next()?);
            if name.is_empty() || name.contains(&b'/') {
                return None;
            }
            Some((OsString::from_vec(name), Entry { size, mtime }))
        })
        .collect()
}

/// Writes a `directorysizes` file through a temporary file and an atomic
/// rename, so that readers never see a partial file.
pub fn save(path: &Path, entries: &HashMap<OsString, Entry>) -> io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".{}.{nanos}.tmp", std::process::id()));
    let tmp = Path::new(&tmp_name);

    let mut contents = String::new();
    for (name, entry) in entries {
        contents.push_str(&format!(
            "{} {} {}\n",
            entry.size,
            entry.mtime,
            encoding::encode_name(name.as_bytes())
        ));
    }
    let result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)
        .and_then(|mut file| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// The total size of a trash directory, in bytes, following the algorithm the
/// specification suggests. Files count by their size; directories by their
/// disk usage, from the cache when the info file has not changed since. The
/// cache is then rewritten without entries for directories no longer there.
pub fn trash_size(trash: &TrashDir) -> Result<u64> {
    let files_dir = trash.files_dir();
    let entries = match fs::read_dir(&files_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).at(&files_dir),
    };

    let cache_path = trash.root().join(FILE_NAME);
    let old = load(&cache_path);
    let mut new = HashMap::new();
    let mut total = 0;

    for entry in entries {
        let entry = entry.at(&files_dir)?;
        let name = entry.file_name();
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).at(&path),
        };
        if !meta.is_dir() {
            total += meta.len();
            continue;
        }
        let info_mtime = fs::metadata(trash.info_path(&name)).ok().map(|m| m.mtime());
        let size = match (old.get(&name), info_mtime) {
            (Some(cached), Some(mtime)) if cached.mtime == mtime => cached.size,
            _ => disk_usage(&path),
        };
        total += size;
        if let Some(mtime) = info_mtime {
            new.insert(name, Entry { size, mtime });
        }
    }

    if new != old {
        // Only a cache: failing to write it does not make the size wrong.
        let _ = save(&cache_path, &new);
    }
    Ok(total)
}

/// Disk space used by `path` and everything under it, like `du -B1`: the
/// allocated blocks, without following symbolic links, counting hard links once.
pub fn disk_usage(path: &Path) -> u64 {
    fn walk(path: &Path, seen: &mut HashSet<(u64, u64)>) -> u64 {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return 0;
        };
        if !meta.is_dir() && meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
            return 0;
        }
        let mut total = meta.blocks() * 512;
        if meta.is_dir()
            && let Ok(entries) = fs::read_dir(path)
        {
            for entry in entries.flatten() {
                total += walk(&entry.path(), seen);
            }
        }
        total
    }
    walk(path, &mut HashSet::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut entries = HashMap::new();
        entries.insert(
            OsString::from("Documents"),
            Entry {
                size: 16384,
                mtime: 15803468,
            },
        );
        entries.insert(
            OsString::from("with space\n%"),
            Entry {
                size: 8192,
                mtime: -1,
            },
        );
        save(&path, &entries).unwrap();
        assert_eq!(load(&path), entries);
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no temporary file is left behind"
        );
    }

    #[test]
    fn load_skips_bad_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(&path, "16384 15803468 Documents\nbad line\n1 2 a%2Fb\n1 2 /abs\n8192 15803582 Another_Folder\n")
            .unwrap();
        let entries = load(&path);
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[&OsString::from("Another_Folder")],
            Entry {
                size: 8192,
                mtime: 15803582
            }
        );
    }
}
