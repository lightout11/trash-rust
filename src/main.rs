use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use chrono::{Local, TimeDelta};
use clap::{Parser, Subcommand};
use trash_rust::{Listing, Problem, Trash, TrashedItem};

/// Trash, list, restore and erase files following the FreeDesktop.org Trash
/// Specification, sharing the trash with desktop file managers.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Move files and directories to the trash
    Put {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// List the trashed items, oldest first
    List,
    /// Move a trashed item back to where it was (the latest one, if several had that path)
    Restore { path: PathBuf },
    /// Permanently delete every trashed item that had this path
    Erase { path: PathBuf },
    /// Permanently delete trashed items
    Empty {
        /// Only items trashed more than this many days ago
        #[arg(long, value_name = "DAYS")]
        older_than: Option<u32>,
    },
    /// Show how much space the trash takes
    Size,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let trash = match Trash::new() {
        Ok(trash) => trash,
        Err(e) => {
            eprintln!("trash: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ok = match cli.command {
        Command::Put { paths } => put(&trash, &paths),
        Command::List => list(&trash),
        Command::Restore { path } => restore(&trash, &path),
        Command::Erase { path } => erase(&trash, &path),
        Command::Empty { older_than } => empty(&trash, older_than),
        Command::Size => size(&trash),
    };
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn put(trash: &Trash, paths: &[PathBuf]) -> bool {
    let mut ok = true;
    for path in paths {
        match trash.put(path) {
            Ok(put) => put
                .warnings
                .iter()
                .for_each(|w| eprintln!("trash: warning: {w}")),
            Err(e) => {
                eprintln!("trash: {e}");
                ok = false;
            }
        }
    }
    ok
}

fn list(trash: &Trash) -> bool {
    let mut listing = trash.list();
    report(&listing.problems);
    listing.items.sort_by_key(|a| a.deletion_date);
    match print_items(&listing.items) {
        Ok(()) => true,
        // The reader, such as `head`, has all it wants.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => true,
        Err(e) => {
            eprintln!("trash: cannot write the list: {e}");
            false
        }
    }
}

fn print_items(items: &[TrashedItem]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    for item in items {
        let date = item.deletion_date.map_or_else(
            || "????-??-?? ??:??:??".to_owned(),
            |d| d.format("%Y-%m-%d %H:%M:%S").to_string(),
        );
        let path = printable(&item.original_path.to_string_lossy());
        writeln!(out, "{date}  {path}")?;
    }
    out.flush()
}

fn restore(trash: &Trash, path: &Path) -> bool {
    let target = lookup_path(path);
    let listing = trash.list();
    // DeletionDate has whole seconds; the info file's mtime breaks ties.
    let info_mtime = |item: &TrashedItem| {
        fs::metadata(item.info_path())
            .and_then(|m| m.modified())
            .ok()
    };
    let Some(item) =
        matching(&listing, &target).max_by_key(|item| (item.deletion_date, info_mtime(item)))
    else {
        eprintln!("trash: {}: not in the trash", target.display());
        return false;
    };
    match item.restore() {
        Ok(dest) => {
            println!("restored {}", dest.display());
            true
        }
        Err(e) => {
            eprintln!("trash: {e}");
            false
        }
    }
}

fn erase(trash: &Trash, path: &Path) -> bool {
    let target = lookup_path(path);
    let listing = trash.list();
    let items: Vec<_> = matching(&listing, &target).collect();
    if items.is_empty() {
        eprintln!("trash: {}: not in the trash", target.display());
        return false;
    }
    erase_all(items)
}

fn empty(trash: &Trash, older_than: Option<u32>) -> bool {
    let listing = trash.list();
    report(&listing.problems);
    let items: Vec<&TrashedItem> = match older_than {
        Some(days) => {
            let cutoff = Local::now().naive_local() - TimeDelta::days(days.into());
            listing
                .items
                .iter()
                .filter(|item| item.deletion_date.is_some_and(|d| d < cutoff))
                .collect()
        }
        None => {
            // Info files whose item is gone hold nothing worth keeping. Files
            // with no info file are left alone: they may still be wanted.
            for problem in &listing.problems {
                if let Problem::MissingFile { info, .. } = problem {
                    let _ = fs::remove_file(info);
                }
            }
            listing.items.iter().collect()
        }
    };
    erase_all(items)
}

fn erase_all(items: Vec<&TrashedItem>) -> bool {
    let mut ok = true;
    for item in items {
        if let Err(e) = item.erase() {
            eprintln!("trash: {e}");
            ok = false;
        }
    }
    ok
}

fn size(trash: &Trash) -> bool {
    match trash.size() {
        Ok(bytes) => {
            println!("{}\t({bytes} bytes)", human(bytes));
            true
        }
        Err(e) => {
            eprintln!("trash: {e}");
            false
        }
    }
}

fn matching<'a>(listing: &'a Listing, target: &'a Path) -> impl Iterator<Item = &'a TrashedItem> {
    listing
        .items
        .iter()
        .filter(move |item| item.original_path == target)
}

fn report(problems: &[Problem]) {
    let mut err = io::stderr().lock();
    for problem in problems {
        // Unlike `eprintln!`, do not panic if stderr is closed, as it can be
        // in `trash list 2>&1 | head`.
        let _ = writeln!(err, "trash: warning: {}", printable(&problem.to_string()));
    }
}

/// `text` with line breaks and other control characters escaped, so that a
/// file name cannot fake extra lines or send commands to the terminal.
fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// The absolute form of a path that may no longer exist, matching how
/// `Trash::put` records paths: the parent resolved where it still exists.
fn lookup_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().unwrap_or_default().join(path)
    };
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => match fs::canonicalize(parent) {
            Ok(parent) => parent.join(name),
            Err(_) => absolute,
        },
        _ => absolute,
    }
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
