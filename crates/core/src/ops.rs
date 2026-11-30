//! File operations on local files: copy, move, delete, rename, new folder.
//!
//! Progress, cancellation and questions go through a [`Reporter`], which lets the UI run an
//! operation on a background thread and still ask the user:
//!
//! - when a target already exists ([`Reporter::conflict`]: overwrite, skip or cancel);
//! - when something fails ([`Reporter::error`]: retry, skip or cancel).
//!
//! Without answers (the default methods), existing targets are skipped and failures are skipped
//! and listed in the [`Report`], so one locked file never stops a copy of a thousand.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What to do with a target that already exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnConflict {
    Overwrite,
    Skip,
    Cancel,
}

/// What to do after a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnError {
    Retry,
    Skip,
    Cancel,
}

/// A file about to be written over: what is there, and what would replace it.
#[derive(Clone, Debug)]
pub struct Conflict {
    pub target: PathBuf,
    /// The source, as shown to the user (a path, or `archive.zip/inner/path`).
    pub source: String,
    pub source_size: Option<u64>,
    pub source_modified: Option<SystemTime>,
    pub target_size: Option<u64>,
    pub target_modified: Option<SystemTime>,
}

impl Conflict {
    /// A conflict for writing `source_meta`'s file over `target` (which exists).
    pub fn new(target: &Path, source: String, source_size: Option<u64>, source_modified: Option<SystemTime>) -> Conflict {
        let meta = fs::metadata(target).ok();
        Conflict {
            target: target.to_path_buf(),
            source,
            source_size,
            source_modified,
            target_size: meta.as_ref().map(fs::Metadata::len),
            target_modified: meta.and_then(|m| m.modified().ok()),
        }
    }
}

/// Receives progress; also asked whether to stop, and what to do about conflicts and failures.
pub trait Reporter {
    /// Called before the work, with the files and bytes to process.
    fn totals(&mut self, _files: u64, _bytes: u64) {}
    /// Starting the file (or folder) `name`.
    fn file(&mut self, _name: &str) {}
    /// `n` more bytes are done.
    fn bytes(&mut self, _n: u64) {}
    /// Return true to stop as soon as possible.
    fn cancelled(&self) -> bool {
        false
    }
    /// The target exists. Default: leave it.
    fn conflict(&mut self, _conflict: &Conflict) -> OnConflict {
        OnConflict::Skip
    }
    /// `what` failed with `error`. Default: skip it (it is listed in the report).
    fn error(&mut self, _what: &str, _error: &io::Error) -> OnError {
        OnError::Skip
    }
}

/// A reporter that ignores everything and never asks (tests, quick operations).
pub struct NoProgress;
impl Reporter for NoProgress {}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub files: u64,
    pub dirs: u64,
    /// Existing targets left alone.
    pub skipped: u64,
    /// Failures that were skipped, and problems that cannot be retried (copying a folder into
    /// itself…), as `path: message`.
    pub errors: Vec<String>,
    pub cancelled: bool,
}

impl Report {
    pub fn merge(&mut self, other: Report) {
        self.files += other.files;
        self.dirs += other.dirs;
        self.skipped += other.skipped;
        self.errors.extend(other.errors);
        self.cancelled |= other.cancelled;
    }
}

/// The result of [`attempt`].
pub enum Attempt<T> {
    Done(T),
    Skipped,
    Cancelled,
}

/// Run `op`, asking the reporter what to do when it fails: retry runs it again, skip lists the
/// error in the report, cancel marks the report cancelled.
pub fn attempt<T>(
    r: &mut dyn Reporter,
    report: &mut Report,
    what: &Path,
    op: impl FnMut(&mut dyn Reporter) -> io::Result<T>,
) -> Attempt<T> {
    attempt_named(r, report, &what.display().to_string(), op)
}

/// [`attempt`] with a description of what is done (e.g. `source to target`).
pub fn attempt_named<T>(
    r: &mut dyn Reporter,
    report: &mut Report,
    what: &str,
    mut op: impl FnMut(&mut dyn Reporter) -> io::Result<T>,
) -> Attempt<T> {
    loop {
        match op(r) {
            Ok(v) => return Attempt::Done(v),
            Err(e) => match r.error(what, &e) {
                OnError::Retry => continue,
                OnError::Skip => {
                    report.errors.push(format!("{what}: {e}"));
                    return Attempt::Skipped;
                }
                OnError::Cancel => {
                    report.cancelled = true;
                    return Attempt::Cancelled;
                }
            },
        }
    }
}

/// Ask about an existing target. `Some(true)`: write over it; `Some(false)`: skip it (counted);
/// `None`: cancelled.
pub fn resolve_conflict(r: &mut dyn Reporter, report: &mut Report, conflict: &Conflict) -> Option<bool> {
    match r.conflict(conflict) {
        OnConflict::Overwrite => Some(true),
        OnConflict::Skip => {
            report.skipped += 1;
            Some(false)
        }
        OnConflict::Cancel => {
            report.cancelled = true;
            None
        }
    }
}

/// Copy `reader` to `writer`, reporting bytes. Returns false if cancelled.
pub fn copy_stream(reader: &mut dyn Read, writer: &mut dyn Write, r: &mut dyn Reporter) -> io::Result<bool> {
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if r.cancelled() {
            return Ok(false);
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        writer.write_all(&buf[..n])?;
        r.bytes(n as u64);
    }
}

/// Files and bytes below the given paths (folders counted recursively, links not followed).
pub fn totals(paths: &[PathBuf]) -> (u64, u64) {
    fn walk(p: &Path, acc: &mut (u64, u64)) {
        let Ok(meta) = fs::symlink_metadata(p) else {
            return;
        };
        if meta.is_dir() {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path(), acc);
                }
            }
        } else {
            acc.0 += 1;
            acc.1 += meta.len();
        }
    }
    let mut acc = (0, 0);
    for p in paths {
        walk(p, &mut acc);
    }
    acc
}

fn name_of(p: &Path) -> io::Result<&std::ffi::OsStr> {
    p.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{} has no name", p.display())))
}

/// Refuse copying a folder into itself, and an item onto itself.
fn check_target(src: &Path, target: &Path) -> io::Result<()> {
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let src_c = canon(src);
    let target_parent = target.parent().map(canon).unwrap_or_default();
    let target_c = target_parent.join(target.file_name().unwrap_or_default());
    if src_c == target_c {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "source and target are the same"));
    }
    if src.is_dir() && target_c.starts_with(&src_c) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "cannot copy a folder into itself"));
    }
    Ok(())
}

/// The target for `src` in `dest`, or a problem that no retry can fix (listed in the report).
fn target_for(src: &Path, dest: &Path, report: &mut Report) -> Option<PathBuf> {
    let target = match name_of(src) {
        Ok(n) => dest.join(n),
        Err(e) => {
            report.errors.push(e.to_string());
            return None;
        }
    };
    if let Err(e) = check_target(src, &target) {
        report.errors.push(format!("{}: {e}", src.display()));
        return None;
    }
    Some(target)
}

/// Copy files and folders into the folder `dest`.
pub fn copy(sources: &[PathBuf], dest: &Path, r: &mut dyn Reporter) -> Report {
    let (files, bytes) = totals(sources);
    r.totals(files, bytes);
    let mut report = Report::default();
    for src in sources {
        if r.cancelled() {
            report.cancelled = true;
        }
        if report.cancelled {
            break;
        }
        if let Some(target) = target_for(src, dest, &mut report) {
            copy_item(src, &target, r, &mut report);
        }
    }
    report
}

fn copy_item(src: &Path, target: &Path, r: &mut dyn Reporter, report: &mut Report) {
    if r.cancelled() {
        report.cancelled = true;
        return;
    }
    let meta = match attempt(r, report, src, |_| fs::symlink_metadata(src)) {
        Attempt::Done(m) => m,
        _ => return,
    };
    r.file(&src.display().to_string());
    let existing = fs::symlink_metadata(target).ok();
    if existing.as_ref().is_some_and(|t| t.is_dir() != meta.is_dir()) {
        // Never replace a whole folder by a file (or the other way round).
        let kind = if meta.is_dir() { "file" } else { "folder" };
        report.errors.push(format!("{}: a {kind} with this name exists", target.display()));
        return;
    }
    if meta.is_dir() {
        // An existing folder is merged into: its files are asked about one by one.
        if !matches!(attempt(r, report, target, |_| fs::create_dir_all(target)), Attempt::Done(())) {
            return;
        }
        report.dirs += 1;
        let entries = match attempt(r, report, src, |_| fs::read_dir(src)) {
            Attempt::Done(rd) => rd,
            _ => return,
        };
        for e in entries.flatten() {
            copy_item(&e.path(), &target.join(e.file_name()), r, report);
            if report.cancelled {
                return;
            }
        }
        if let Ok(t) = meta.modified() {
            let _ = File::open(target).and_then(|f| f.set_modified(t));
        }
        return;
    }
    if existing.is_some() {
        let conflict = Conflict::new(target, src.display().to_string(), Some(meta.len()), meta.modified().ok());
        match resolve_conflict(r, report, &conflict) {
            Some(true) => {}
            Some(false) => {
                r.bytes(meta.len());
                return;
            }
            None => return,
        }
    }
    let what = format!("{} to {}", src.display(), target.display());
    match attempt_named(r, report, &what, |r| copy_file(src, target, &meta, r)) {
        Attempt::Done(true) => report.files += 1,
        Attempt::Done(false) => report.cancelled = true,
        Attempt::Skipped | Attempt::Cancelled => {}
    }
}

/// Copy one file. Small files use the OS copy (which clones on APFS / ReFS and keeps permissions);
/// big ones are streamed so progress and cancel work within the file.
fn copy_file(src: &Path, target: &Path, meta: &fs::Metadata, r: &mut dyn Reporter) -> io::Result<bool> {
    const STREAM_ABOVE: u64 = 16 * 1024 * 1024;
    if meta.len() <= STREAM_ABOVE {
        fs::copy(src, target)?;
        r.bytes(meta.len());
    } else {
        let mut input = File::open(src)?;
        let mut output = File::create(target)?;
        if !copy_stream(&mut input, &mut output, r)? {
            drop(output);
            let _ = fs::remove_file(target);
            return Ok(false);
        }
        let _ = fs::set_permissions(target, meta.permissions());
    }
    if let Ok(t) = meta.modified() {
        let _ = File::options().write(true).open(target).and_then(|f| f.set_modified(t));
    }
    Ok(true)
}

/// Move files and folders into the folder `dest`: a rename where possible, otherwise copy and
/// delete (the source is only deleted when its copy had no errors or skipped files).
pub fn move_to(sources: &[PathBuf], dest: &Path, r: &mut dyn Reporter) -> Report {
    let (files, bytes) = totals(sources);
    r.totals(files, bytes);
    let mut report = Report::default();
    for src in sources {
        if r.cancelled() {
            report.cancelled = true;
        }
        if report.cancelled {
            break;
        }
        let Some(target) = target_for(src, dest, &mut report) else { continue };
        r.file(&src.display().to_string());
        let existing = fs::symlink_metadata(&target).ok();
        let src_is_dir = src.is_dir();
        if existing.as_ref().is_some_and(|t| t.is_dir() != src_is_dir) {
            let kind = if src_is_dir { "file" } else { "folder" };
            report.errors.push(format!("{}: a {kind} with this name exists", target.display()));
            continue;
        }
        if existing.is_some() && !src_is_dir {
            let meta = fs::metadata(src).ok();
            let conflict = Conflict::new(
                &target,
                src.display().to_string(),
                meta.as_ref().map(fs::Metadata::len),
                meta.and_then(|m| m.modified().ok()),
            );
            match resolve_conflict(r, &mut report, &conflict) {
                Some(true) => {
                    if !matches!(attempt(r, &mut report, &target, |_| remove_path(&target)), Attempt::Done(())) {
                        continue;
                    }
                }
                Some(false) => continue,
                None => break,
            }
        }
        // Folders that exist on both sides are merged by copy + delete.
        if !(existing.is_some() && src_is_dir) && fs::rename(src, &target).is_ok() {
            let (f, b) = totals(std::slice::from_ref(&target));
            r.bytes(b);
            report.files += f.max(1);
            continue;
        }
        let mut item = Report::default();
        copy_item(src, &target, r, &mut item);
        let clean = item.errors.is_empty() && item.skipped == 0 && !item.cancelled;
        report.merge(item);
        if clean {
            let _ = attempt(r, &mut report, src, |_| remove_path(src));
        }
    }
    report
}

fn remove_path(p: &Path) -> io::Result<()> {
    if fs::symlink_metadata(p)?.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) }
}

/// Delete files and folders: to the trash / recycle bin, or permanently.
pub fn delete(paths: &[PathBuf], to_trash: bool, r: &mut dyn Reporter) -> Report {
    r.totals(paths.len() as u64, 0);
    let mut report = Report::default();
    for p in paths {
        if r.cancelled() {
            report.cancelled = true;
        }
        if report.cancelled {
            break;
        }
        r.file(&p.display().to_string());
        let op =
            |_: &mut dyn Reporter| if to_trash { trash::delete(p).map_err(|e| io::Error::other(e.to_string())) } else { remove_path(p) };
        if let Attempt::Done(()) = attempt(r, &mut report, p, op) {
            report.files += 1;
        }
    }
    report
}

/// Create the folder `name` inside `dir` (nested names like `a/b` allowed).
pub fn mkdir(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let name = name.trim();
    if name.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty name"));
    }
    let path = dir.join(name);
    if path.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} already exists", path.display())));
    }
    fs::create_dir_all(&path)?;
    Ok(path)
}

/// Rename `src` within its folder.
pub fn rename(src: &Path, new_name: &str) -> io::Result<PathBuf> {
    let new_name = new_name.trim();
    if new_name.is_empty() || new_name.contains(['/', '\\']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid name"));
    }
    let target = src.with_file_name(new_name);
    // A case-only rename on a case-insensitive file system "exists" already: allow it.
    let case_only = target.to_string_lossy().to_lowercase() == src.to_string_lossy().to_lowercase();
    if target.exists() && !case_only {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{new_name} already exists")));
    }
    fs::rename(src, &target)?;
    Ok(target)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Answers questions from a script, and records what it was asked.
    #[derive(Default)]
    pub(crate) struct Scripted {
        pub conflicts: VecDeque<OnConflict>,
        pub errors: VecDeque<OnError>,
        pub asked_conflicts: Vec<PathBuf>,
        pub asked_errors: Vec<String>,
        /// Run before answering an error (e.g. to fix the cause before a retry).
        pub on_error: Option<Box<dyn FnMut()>>,
    }

    impl Reporter for Scripted {
        fn conflict(&mut self, c: &Conflict) -> OnConflict {
            self.asked_conflicts.push(c.target.clone());
            self.conflicts.pop_front().unwrap_or(OnConflict::Skip)
        }
        fn error(&mut self, what: &str, _e: &io::Error) -> OnError {
            self.asked_errors.push(what.to_string());
            if let Some(f) = &mut self.on_error {
                f();
            }
            self.errors.pop_front().unwrap_or(OnError::Skip)
        }
    }

    fn tree(root: &Path) {
        fs::create_dir_all(root.join("src/sub")).unwrap();
        fs::write(root.join("src/a.txt"), b"aaa").unwrap();
        fs::write(root.join("src/sub/b.txt"), b"bbbb").unwrap();
    }

    #[test]
    fn copy_folder_then_existing_files_are_asked_about() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let dest = d.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let rep = copy(&[d.path().join("src")], &dest, &mut NoProgress);
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!(rep.files, 2);
        assert_eq!(fs::read(dest.join("src/sub/b.txt")).unwrap(), b"bbbb");

        // Without answers: existing files are kept.
        fs::write(dest.join("src/a.txt"), b"changed").unwrap();
        let rep = copy(&[d.path().join("src")], &dest, &mut NoProgress);
        assert_eq!((rep.files, rep.skipped), (0, 2));
        assert_eq!(fs::read(dest.join("src/a.txt")).unwrap(), b"changed");

        // Overwrite the first, skip the second: each existing file is asked about.
        let mut r = Scripted { conflicts: [OnConflict::Overwrite, OnConflict::Skip].into(), ..Default::default() };
        let rep = copy(&[d.path().join("src")], &dest, &mut r);
        assert_eq!(r.asked_conflicts.len(), 2);
        assert_eq!((rep.files, rep.skipped), (1, 1));
        let first = &r.asked_conflicts[0];
        let expected: &[u8] = if first.ends_with("a.txt") { b"aaa" } else { b"bbbb" };
        assert_eq!(fs::read(first).unwrap(), expected);
    }

    #[test]
    fn cancel_on_conflict_stops_everything() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let dest = d.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("a.txt"), b"old").unwrap();
        let mut r = Scripted { conflicts: [OnConflict::Cancel].into(), ..Default::default() };
        let rep = copy(&[d.path().join("src/a.txt"), d.path().join("src/sub")], &dest, &mut r);
        assert!(rep.cancelled);
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"old");
        assert!(!dest.join("sub").exists(), "nothing after the cancel is copied");
    }

    #[test]
    fn move_asks_and_overwrites() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let dest = d.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("a.txt"), b"old").unwrap();
        let mut r = Scripted { conflicts: [OnConflict::Overwrite].into(), ..Default::default() };
        let rep = move_to(&[d.path().join("src/a.txt")], &dest, &mut r);
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"aaa");
        assert!(!d.path().join("src/a.txt").exists());

        // Skipped: the source stays.
        fs::write(d.path().join("src/a.txt"), b"again").unwrap();
        let mut r = Scripted { conflicts: [OnConflict::Skip].into(), ..Default::default() };
        let rep = move_to(&[d.path().join("src/a.txt")], &dest, &mut r);
        assert_eq!(rep.skipped, 1);
        assert!(d.path().join("src/a.txt").exists());
    }

    #[test]
    #[allow(clippy::permissions_set_readonly_false)]
    fn failure_can_be_retried_after_fixing_it() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let dest = d.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let locked = dest.join("a.txt");
        fs::write(&locked, b"old").unwrap();
        let set_readonly = |p: &Path, ro: bool| {
            let mut perm = fs::metadata(p).unwrap().permissions();
            perm.set_readonly(ro);
            fs::set_permissions(p, perm).unwrap();
        };
        set_readonly(&locked, true);
        let unlock = locked.clone();
        let mut r = Scripted {
            conflicts: [OnConflict::Overwrite].into(),
            errors: [OnError::Retry].into(),
            on_error: Some(Box::new(move || set_readonly(&unlock, false))),
            ..Default::default()
        };
        let rep = copy(&[d.path().join("src/a.txt")], &dest, &mut r);
        assert_eq!(r.asked_errors.len(), 1, "writing over a read-only file fails once");
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!(fs::read(&locked).unwrap(), b"aaa");
    }

    #[test]
    fn skipped_failures_are_listed_and_cancel_stops() {
        let d = tempfile::tempdir().unwrap();
        let missing = [d.path().join("gone1"), d.path().join("gone2")];
        let mut r = Scripted { errors: [OnError::Skip, OnError::Skip].into(), ..Default::default() };
        let rep = delete(&missing, false, &mut r);
        assert_eq!((r.asked_errors.len(), rep.errors.len(), rep.files), (2, 2, 0));

        let mut r = Scripted { errors: [OnError::Cancel].into(), ..Default::default() };
        let rep = delete(&missing, false, &mut r);
        assert!(rep.cancelled);
        assert_eq!(r.asked_errors.len(), 1, "nothing is tried after cancel");
    }

    #[test]
    fn refuses_copy_into_itself() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let rep = copy(&[d.path().join("src")], &d.path().join("src/sub"), &mut NoProgress);
        assert_eq!(rep.errors.len(), 1);
        let rep = copy(&[d.path().join("src/a.txt")], &d.path().join("src"), &mut NoProgress);
        assert_eq!(rep.errors.len(), 1);
    }

    #[test]
    fn move_and_merge() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let dest = d.path().join("dest");
        fs::create_dir_all(dest.join("src")).unwrap();
        fs::write(dest.join("src/existing.txt"), b"keep").unwrap();
        let rep = move_to(&[d.path().join("src")], &dest, &mut NoProgress);
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert!(!d.path().join("src").exists());
        assert!(dest.join("src/sub/b.txt").exists());
        assert!(dest.join("src/existing.txt").exists());
    }

    #[test]
    fn delete_rename_mkdir() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let made = mkdir(d.path(), "new/nested").unwrap();
        assert!(made.is_dir());
        assert!(mkdir(d.path(), "new").is_err());
        let renamed = rename(&d.path().join("src/a.txt"), "c.txt").unwrap();
        assert!(renamed.exists());
        assert!(rename(&renamed, "../x").is_err());
        let rep = delete(&[d.path().join("src"), d.path().join("new")], false, &mut NoProgress);
        assert!(rep.errors.is_empty());
        assert!(!d.path().join("src").exists());
    }
}
