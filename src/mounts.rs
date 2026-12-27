//! Finding mount points and the top directory of a file.

use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::error::{Context, Result};

/// The mount points of the system, from `/proc/self/mountinfo`, or
/// `/proc/mounts` where that is missing.
pub fn mount_points() -> Vec<PathBuf> {
    let (text, field) = match fs::read("/proc/self/mountinfo") {
        Ok(bytes) => (bytes, 4),
        Err(_) => (fs::read("/proc/mounts").unwrap_or_default(), 1),
    };
    let mut points: Vec<PathBuf> = text
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            line.split(|&b| b == b' ')
                .filter(|f| !f.is_empty())
                .nth(field)
        })
        .map(|field| PathBuf::from(std::ffi::OsString::from_vec(unescape(field))))
        .collect();
    points.sort();
    points.dedup();
    points
}

/// Undoes the `\ooo` octal escapes the kernel uses for spaces and the like.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        if field[i] == b'\\' && i + 3 < field.len() {
            let digits = &field[i + 1..i + 4];
            if digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                out.push(
                    digits
                        .iter()
                        .fold(0u8, |acc, d| acc.wrapping_mul(8) + (d - b'0')),
                );
                i += 4;
                continue;
            }
        }
        out.push(field[i]);
        i += 1;
    }
    out
}

/// The top directory of the file system `path` is on: its highest ancestor
/// on the same device. `path` must be absolute with a canonical parent;
/// `dev` is the device from `lstat(path)`. If `path` is itself a mount point
/// the result is `path`.
pub fn topdir(path: &Path, dev: u64) -> Result<PathBuf> {
    let mut current = path;
    while let Some(parent) = current.parent() {
        if fs::metadata(parent).at(parent)?.dev() != dev {
            break;
        }
        current = parent;
    }
    Ok(current.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_octal() {
        assert_eq!(unescape(br"/media/My\040Disk"), b"/media/My Disk");
        assert_eq!(unescape(br"/a\134b"), br"/a\b");
        assert_eq!(unescape(br"/odd\04"), br"/odd\04");
    }

    #[test]
    fn root_is_a_mount_point() {
        if Path::new("/proc/self/mountinfo").exists() {
            assert!(mount_points().contains(&PathBuf::from("/")));
        }
    }
}
