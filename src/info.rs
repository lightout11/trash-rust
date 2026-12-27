//! The `.trashinfo` file format.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use chrono::NaiveDateTime;

use crate::encoding;

/// The first line of every `.trashinfo` file.
pub const HEADER: &str = "[Trash Info]";
/// The extension of the files in `$trash/info`.
pub const EXTENSION: &str = ".trashinfo";

const WRITE_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";
const READ_FORMATS: &[&str] = &[
    "%Y-%m-%dT%H:%M:%S",
    "%Y-%m-%dT%H:%M:%S%.f",
    // The form used by the example in the specification.
    "%Y%m%dT%H:%M:%S",
];

/// The contents of a `.trashinfo` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashInfo {
    /// The original location, decoded, exactly as stored: absolute, or
    /// relative to the directory the trash directory belongs to.
    pub path: PathBuf,
    /// When the item was trashed, in local time. `None` if the key is missing
    /// or unreadable: the item is still listed and can still be restored.
    pub deletion_date: Option<NaiveDateTime>,
}

impl TrashInfo {
    pub fn new(path: impl Into<PathBuf>, deletion_date: NaiveDateTime) -> Self {
        TrashInfo {
            path: path.into(),
            deletion_date: Some(deletion_date),
        }
    }

    /// Parses a `.trashinfo` file.
    ///
    /// Following the specification, only the `[Trash Info]` first line and
    /// the first `Path=` and `DeletionDate=` lines count; anything else is
    /// ignored. Keys after another `[group]` header are not part of the
    /// `[Trash Info]` group and are ignored too.
    pub fn parse(content: &str) -> Result<Self, String> {
        let mut lines = content.lines();
        let first = lines
            .next()
            .map(|l| l.trim_start_matches('\u{feff}').trim_end());
        if first != Some(HEADER) {
            return Err(format!("the first line is not {HEADER}"));
        }

        let mut path = None;
        let mut date = None;
        for line in lines {
            if line.starts_with('[') {
                break;
            }
            if path.is_none()
                && let Some(value) = line.strip_prefix("Path=")
            {
                path = Some(value);
                continue;
            }
            if date.is_none()
                && let Some(value) = line.strip_prefix("DeletionDate=")
            {
                date = Some(value);
            }
        }

        let path = path.ok_or("no Path key")?;
        if path.is_empty() {
            return Err("the Path key is empty".into());
        }
        Ok(TrashInfo {
            path: PathBuf::from(OsString::from_vec(encoding::decode(path))),
            deletion_date: date.and_then(parse_date),
        })
    }

    /// Serializes to the contents of a `.trashinfo` file.
    pub fn to_contents(&self) -> String {
        let mut out = format!(
            "{HEADER}\nPath={}\n",
            encoding::encode_path(self.path.as_os_str().as_bytes())
        );
        if let Some(date) = self.deletion_date {
            out.push_str(&format!("DeletionDate={}\n", date.format(WRITE_FORMAT)));
        }
        out
    }
}

fn parse_date(value: &str) -> Option<NaiveDateTime> {
    let value = value.trim();
    READ_FORMATS
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn date(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, s)
            .unwrap()
    }

    #[test]
    fn writes_the_specified_format() {
        let info = TrashInfo::new("/home/u/my file.txt", date(2004, 8, 31, 22, 32, 8));
        assert_eq!(
            info.to_contents(),
            "[Trash Info]\nPath=/home/u/my%20file.txt\nDeletionDate=2004-08-31T22:32:08\n"
        );
        assert_eq!(TrashInfo::parse(&info.to_contents()).unwrap(), info);
    }

    #[test]
    fn parses_the_example_from_the_specification() {
        let info = TrashInfo::parse(
            "[Trash Info]\nPath=foo/bar/meow.bow-wow\nDeletionDate=20040831T22:32:08\n",
        )
        .unwrap();
        assert_eq!(info.path, PathBuf::from("foo/bar/meow.bow-wow"));
        assert_eq!(info.deletion_date, Some(date(2004, 8, 31, 22, 32, 8)));
    }

    #[test]
    fn first_occurrence_wins_and_other_lines_are_ignored() {
        let info = TrashInfo::parse(
            "[Trash Info]\nComment=x\nPath=/a\nPath=/b\nDeletionDate=2020-01-02T03:04:05\n\
             DeletionDate=1999-01-01T00:00:00\n[Other]\nPath=/c\n",
        )
        .unwrap();
        assert_eq!(info.path, PathBuf::from("/a"));
        assert_eq!(info.deletion_date, Some(date(2020, 1, 2, 3, 4, 5)));
    }

    #[test]
    fn rejects_bad_files() {
        assert!(TrashInfo::parse("").is_err());
        assert!(TrashInfo::parse("Path=/a\n[Trash Info]\n").is_err());
        assert!(TrashInfo::parse("[Trash Info]\nDeletionDate=2020-01-02T03:04:05\n").is_err());
        assert!(TrashInfo::parse("[Trash Info]\n[Other]\nPath=/a\n").is_err());
    }

    #[test]
    fn a_bad_date_does_not_hide_the_item() {
        let info =
            TrashInfo::parse("[Trash Info]\r\nPath=/a\r\nDeletionDate=yesterday\r\n").unwrap();
        assert_eq!(info.path, PathBuf::from("/a"));
        assert_eq!(info.deletion_date, None);
    }
}
