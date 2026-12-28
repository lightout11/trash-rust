use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};

use tempfile::TempDir;
use trash_rust::{Error, Problem, Trash, TrashDir, TrashInfo, TrashKind};

/// A data home and a working directory, both on the temp file system.
fn setup() -> (TempDir, Trash) {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("work")).unwrap();
    let trash = Trash::with_data_home(tmp.path().join("data"));
    (tmp, trash)
}

fn info_of(path: &Path) -> TrashInfo {
    TrashInfo::parse(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn put_list_restore() {
    let (tmp, trash) = setup();
    let file = tmp.path().join("work/my file.txt");
    fs::write(&file, "hello").unwrap();

    let put = trash.put(&file).unwrap();
    let item = put.item;
    assert!(put.warnings.is_empty());
    assert!(!file.exists());
    assert_eq!(item.trash.kind(), TrashKind::Home);
    assert_eq!(fs::read_to_string(item.files_path()).unwrap(), "hello");

    // The info file records the absolute original path, percent-encoded.
    let file = fs::canonicalize(tmp.path().join("work"))
        .unwrap()
        .join("my file.txt");
    let raw = fs::read_to_string(item.info_path()).unwrap();
    assert!(raw.starts_with("[Trash Info]\nPath=/"), "{raw}");
    assert!(raw.contains("my%20file.txt\nDeletionDate="), "{raw}");
    assert_eq!(info_of(&item.info_path()).path, file);

    let listing = trash.home().list().unwrap();
    assert_eq!(listing.items, vec![item.clone()]);
    assert!(listing.problems.is_empty());

    assert_eq!(item.restore().unwrap(), file);
    assert_eq!(fs::read_to_string(&file).unwrap(), "hello");
    assert!(trash.home().list().unwrap().items.is_empty());
}

#[test]
fn same_name_twice_gets_two_entries() {
    let (tmp, trash) = setup();
    let file = tmp.path().join("work/a.txt");
    fs::write(&file, "1").unwrap();
    let first = trash.put(&file).unwrap().item;
    fs::write(&file, "2").unwrap();
    let second = trash.put(&file).unwrap().item;

    assert_eq!(first.name, "a.txt");
    assert_eq!(second.name, "a.2.txt");
    assert_eq!(first.original_path, second.original_path);
    assert_eq!(trash.home().list().unwrap().items.len(), 2);

    // Restoring onto an existing file is refused, never overwriting it.
    second.restore().unwrap();
    assert!(matches!(first.restore(), Err(Error::Exists(_))));
    assert_eq!(fs::read_to_string(&file).unwrap(), "2");
}

#[test]
fn a_file_without_info_is_never_overwritten() {
    let (tmp, trash) = setup();
    trash.home().create().unwrap();
    fs::write(trash.home().files_dir().join("a"), "orphan").unwrap();

    let file = tmp.path().join("work/a");
    fs::write(&file, "new").unwrap();
    let item = trash.put(&file).unwrap().item;
    assert_eq!(item.name, "a.2");
    assert_eq!(
        fs::read_to_string(trash.home().files_dir().join("a")).unwrap(),
        "orphan"
    );
    assert!(!trash.home().info_dir().join("a.trashinfo").exists());

    let problems = trash.home().list().unwrap().problems;
    assert_eq!(
        problems,
        vec![Problem::MissingInfo {
            file: trash.home().files_dir().join("a")
        }]
    );
}

#[test]
fn directories_and_symlinks() {
    let (tmp, trash) = setup();
    let dir = tmp.path().join("work/dir");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("sub/f"), vec![0u8; 10000]).unwrap();
    let link = tmp.path().join("work/link");
    symlink(&dir, &link).unwrap();

    let link_item = trash.put(&link).unwrap().item;
    assert!(
        fs::symlink_metadata(link_item.files_path())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(dir.exists(), "the link's target is untouched");

    let dir_item = trash.put(&dir).unwrap().item;
    assert!(dir_item.files_path().join("sub/f").exists());

    // The size counts the directory from disk and caches it.
    let size = trash_rust::trash_size(trash.home()).unwrap();
    assert!(size >= 10000, "{size}");
    let cache = fs::read_to_string(trash.home().root().join("directorysizes")).unwrap();
    assert!(cache.ends_with(" dir\n"), "{cache}");
    assert_eq!(cache.lines().count(), 1, "only directories are cached");

    dir_item.erase().unwrap();
    assert!(!dir_item.files_path().exists());
    assert!(!dir_item.info_path().exists());
    trash_rust::trash_size(trash.home()).unwrap();
    assert_eq!(
        fs::read_to_string(trash.home().root().join("directorysizes")).unwrap(),
        ""
    );
}

#[test]
fn erasing_a_read_only_tree() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, trash) = setup();
    let dir = tmp.path().join("work/ro");
    fs::create_dir_all(dir.join("inner")).unwrap();
    fs::write(dir.join("inner/f"), "x").unwrap();
    fs::set_permissions(dir.join("inner"), fs::Permissions::from_mode(0o500)).unwrap();

    let item = trash.put(&dir).unwrap().item;
    item.erase().unwrap();
    assert!(!item.files_path().exists());
}

#[test]
fn refuses_what_must_not_be_trashed() {
    let (tmp, trash) = setup();
    assert!(matches!(
        trash.put(tmp.path().join("work/missing")),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(trash.put(".."), Err(Error::InvalidName(_))));

    let file = tmp.path().join("work/f");
    fs::write(&file, "").unwrap();
    let item = trash.put(&file).unwrap().item;
    assert!(matches!(
        trash.put(item.files_path()),
        Err(Error::InsideTrash(_))
    ));
    assert!(matches!(
        trash.put(tmp.path().join("data")),
        Err(Error::ContainsTrash(_))
    ));
}

#[test]
fn top_directory_trash_stores_relative_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let topdir = fs::canonicalize(tmp.path()).unwrap();
    fs::create_dir(topdir.join("docs")).unwrap();
    let file = topdir.join("docs/a b");
    fs::write(&file, "x").unwrap();

    let dir = TrashDir::new(topdir.join(".Trash-1000"), &topdir, TrashKind::UserTopdir);
    let item = dir.put(&file).unwrap();
    assert_eq!(info_of(&item.info_path()).path, Path::new("docs/a b"));
    assert!(
        fs::read_to_string(item.info_path())
            .unwrap()
            .contains("Path=docs/a%20b\n")
    );

    let listed = dir.list().unwrap().items;
    assert_eq!(listed[0].original_path, file);
    listed[0].restore().unwrap();
    assert!(file.exists());
}

#[test]
fn reads_info_files_written_by_others() {
    let (_tmp, trash) = setup();
    let home = trash.home();
    home.create().unwrap();
    fs::write(home.files_dir().join("x"), "").unwrap();
    fs::write(
        home.info_dir().join("x.trashinfo"),
        "[Trash Info]\nPath=/home/u/%C3%A9t%C3%A9.txt\nDeletionDate=20040831T22:32:08\nX-Extra=1\n",
    )
    .unwrap();
    fs::write(home.info_dir().join("bad.trashinfo"), "garbage").unwrap();
    fs::write(
        home.info_dir().join("gone.trashinfo"),
        "[Trash Info]\nPath=/gone\n",
    )
    .unwrap();

    let listing = home.list().unwrap();
    assert_eq!(listing.items.len(), 1);
    assert_eq!(listing.items[0].original_path, Path::new("/home/u/été.txt"));
    assert_eq!(listing.problems.len(), 2);
    assert!(
        listing
            .problems
            .iter()
            .any(|p| matches!(p, Problem::InvalidInfo { .. }))
    );
    assert!(
        listing
            .problems
            .iter()
            .any(|p| matches!(p, Problem::MissingFile { .. }))
    );
}

/// `trash list`, run on the trash that `setup` made in `tmp`.
fn list_command(tmp: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trash"));
    command
        .arg("list")
        .env("XDG_DATA_HOME", tmp.path().join("data"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[test]
fn list_stops_quietly_when_the_reader_closes_the_pipe() {
    let (tmp, trash) = setup();
    let home = trash.home();
    home.create().unwrap();
    // Well over the 64 KiB a pipe holds, so the write is sure to fail.
    let long = "x".repeat(200);
    for i in 0..1000 {
        fs::write(home.files_dir().join(i.to_string()), "").unwrap();
        fs::write(
            home.info_dir().join(format!("{i}.trashinfo")),
            format!("[Trash Info]\nPath=/{long}/{i}\nDeletionDate=2020-01-02T03:04:05\n"),
        )
        .unwrap();
    }

    let mut child = list_command(&tmp).spawn().unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}: {stderr}", output.status);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(!stderr.contains("Broken pipe"), "{stderr}");
}

#[test]
fn refuses_stored_paths_with_parent_components() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    for kind in [TrashKind::Home, TrashKind::UserTopdir] {
        let dir = TrashDir::new(base.join(format!("{kind:?}")), base, kind);
        dir.create().unwrap();
        let add = |name: &str, path: &str| {
            fs::write(dir.files_dir().join(name), "").unwrap();
            fs::write(
                dir.info_dir().join(format!("{name}.trashinfo")),
                format!("[Trash Info]\nPath={path}\n"),
            )
            .unwrap();
        };
        let bad = ["../a", "a/../../b", "a/..", "/a/../b", "%2E%2E/a", "..%2Fa"];
        for (i, path) in bad.iter().enumerate() {
            add(&format!("bad{i}"), path);
        }
        // Dots inside a name are not a ".." directory.
        add("good", "docs/..a..b..");

        let listing = dir.list().unwrap();
        let paths: Vec<_> = listing.items.iter().map(|i| &i.original_path).collect();
        assert_eq!(paths, [&base.join("docs/..a..b..")]);
        assert_eq!(listing.problems.len(), bad.len());
        for problem in &listing.problems {
            assert!(
                matches!(problem, Problem::InvalidInfo { reason, .. } if reason.contains("..")),
                "{problem:?}"
            );
        }
    }
}

#[test]
fn list_escapes_control_characters() {
    let (tmp, trash) = setup();
    let file = tmp.path().join("work/a\nb\r\u{1b}[31mré\u{9b}d\u{2028}");
    fs::write(&file, "").unwrap();
    trash.put(&file).unwrap();
    // Names in warnings are printed by `list` too.
    fs::write(trash.home().files_dir().join("or\nphan\u{1b}[2J"), "").unwrap();

    let output = list_command(&tmp).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stdout.contains(r"/a\nb\r\u{1b}[31mré\u{9b}d\u{2028}"),
        "{stdout:?}"
    );
    assert!(stderr.contains(r"/or\nphan\u{1b}[2J"), "{stderr:?}");
    for text in [stdout, stderr] {
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
    }
}
