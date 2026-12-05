//! Commit a completed download to a user-chosen path.
//!
//! Backend-only save primitive. The caller validates the fetch against the current
//! message and runs the blocking copy off the UI thread. This module never opens a
//! downloaded file as an executable and never sends it to another application; it
//! copies bytes and reports the final path.
//!
//! # Scope
//! This is a backend-style deliverable. The session wires the primitives here; the
//! next step adds the native Save/Choose-folder dialogs and the Downloads resolver.
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
};

use crate::telegram::document::MAX_DOWNLOAD_BYTES;

/// Telegram's maximum size for a single file transfer. A completed file larger
/// than this is never a valid save (TDLib will never deliver one), so it is safe
/// to reject up front rather than stream it uselessly. 4 GiB is the documented
/// cap that TDLib enforces for a file download.
pub const MAX_SAVE_BYTES: u64 = MAX_DOWNLOAD_BYTES as u64;

/// The highest collision suffix we will try before giving up (0..=999).
const MAX_COLLISION_INDEX: u32 = 999;

/// The TDLib `files_directory` subtrees that hold completed downloads we may copy
/// from. These are the user-downloaded media kinds; everything else either is a
/// derived cache (thumbnails, profile photos, wallpapers), a temp/ongoing slot, or
/// a secret-chat download that lives outside the ordinary download layout.
const ALLOWED_SOURCE_SUBDIRS: &[&str] = &[
    "documents",
    "videos",
    "photos",
    "music",
    "voice",
    "video_notes",
    "animations",
    "stickers",
];

/// A user-facing copy failure. `Display` never includes a path or file name, so it
/// is safe to show in the UI without leaking where TDLib stores anything.
#[derive(Debug, PartialEq, Eq)]
pub enum SaveError {
    /// The source is not (yet) a regular, fully downloaded file: it lives outside
    /// the allowed cache subtrees, is a partial download, or is missing.
    NotDownloaded,
    /// The source or the chosen destination is un-saveable (source escaped the
    /// cache, destination is inside the TDLib root, or the target path is invalid).
    NotWritable,
    /// The file is larger than [`MAX_SAVE_BYTES`].
    TooLarge,
    /// The destination directory could not be written to (I/O failure).
    WriteFailed,
    /// More than 999 files with the same name already exist.
    TooManyCollisions,
    /// The copy was aborted by the caller (shared cancellation flag) before it could
    /// commit; no file is left behind.
    Cancelled,
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            SaveError::NotDownloaded => "The file is not downloaded yet",
            SaveError::NotWritable => "This file can't be saved",
            SaveError::TooLarge => "Too large",
            SaveError::WriteFailed => "Couldn't write to that folder",
            SaveError::TooManyCollisions => "Too many files with that name",
            SaveError::Cancelled => "Cancelled",
        };
        f.write_str(message)
    }
}

impl std::error::Error for SaveError {}

/// The collision-suffixed form of `base`, or `base` unchanged when `n == 0`.
///
/// The stem/extension are split on the **last** dot of the basename. A dotfile such
/// as `.bashrc` has no extension (the leading dot is not a separator), so it becomes
/// `.bashrc (1)`. A multi-dot name such as `archive.tar.gz` is treated as stem
/// `archive.tar` with extension `.gz`, which intentionally yields `archive.tar (1).gz`
/// (acceptable: the trailing extension stays attached to the real suffix).
pub fn collision_name(base: &str, n: u32) -> String {
    if n == 0 {
        return base.to_string();
    }
    match last_extension(base) {
        Some(dot) => {
            let (stem, ext) = base.split_at(dot);
            format!("{stem} ({n}){ext}")
        }
        None => format!("{base} ({n})"),
    }
}

/// The byte index of the last `.` that is a real extension separator, or `None` for
/// a name with no extension (including a leading-dot dotfile, whose only dot is not a
/// separator).
fn last_extension(base: &str) -> Option<usize> {
    let dot = base.rfind('.')?;
    if dot == 0 { None } else { Some(dot) }
}

/// Save a completed download to an exact destination path (mode (a)).
///
/// `dest` is the absolute path the user approved in a Save dialog. If it already
/// exists, the file is auto-renamed (for example `x (1).ext`) instead of overwritten;
/// the original file is never touched. The final path actually written is returned.
///
/// `cancel` is shared: when set, the copy aborts before committing and no file is
/// left behind. The check is `Acquire` and is polled before staging, during each
/// copy chunk, and immediately before each commit attempt.
pub fn save_to_path(
    files_root: PathBuf,
    source: PathBuf,
    dest: PathBuf,
    expected_size: Option<u64>,
    cancel: &AtomicBool,
) -> Result<PathBuf, SaveError> {
    let parent = dest.parent().ok_or(SaveError::NotWritable)?.to_path_buf();
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .ok_or(SaveError::NotWritable)?;
    save_to_dir(files_root, source, parent, name, expected_size, cancel)
}

/// Save a completed download into `dest_dir` under `name` (mode (b)).
///
/// This is the "Save to Downloads" / folder-export entry point: the directory is
/// fixed and the caller supplies a suggested basename. Collisions auto-rename.
pub fn save_to_dir(
    files_root: PathBuf,
    source: PathBuf,
    dest_dir: PathBuf,
    name: String,
    expected_size: Option<u64>,
    cancel: &AtomicBool,
) -> Result<PathBuf, SaveError> {
    let name = if name.trim().is_empty() {
        "file"
    } else {
        name.trim()
    };
    save_copy(&files_root, &source, &dest_dir, name, expected_size, cancel)
}

/// Run [`save_to_path`] on a detached thread and deliver the outcome over a channel,
/// tagged with the caller's `token`, so the UI thread can poll without blocking. Drop
/// the receiver to abandon it: the eventual send is ignored.
///
/// `cancel` is cloned into the worker. Setting it aborts the copy before commit (no
/// file is left behind) and yields [`SaveError::Cancelled`].
pub fn spawn_save(
    files_root: PathBuf,
    source: PathBuf,
    dest: PathBuf,
    expected_size: Option<u64>,
    cancel: Arc<AtomicBool>,
    token: String,
) -> Receiver<(String, Result<PathBuf, SaveError>)> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let result = save_to_path(files_root, source, dest, expected_size, &cancel);
        let _ = tx.send((token, result));
    });
    rx
}

/// The core copy: validate the source and destination, stage into the destination
/// directory, and atomically publish the staged bytes (no-clobber, auto-rename).
fn save_copy(
    files_root: &Path,
    source: &Path,
    dest_dir: &Path,
    name: &str,
    expected_size: Option<u64>,
    cancel: &AtomicBool,
) -> Result<PathBuf, SaveError> {
    // Abort immediately if the caller already cancelled (nothing was staged yet).
    if cancel.load(Ordering::Acquire) {
        return Err(SaveError::Cancelled);
    }
    // Reject an oversized transfer before touching the disk.
    if let Some(size) = expected_size
        && size > MAX_SAVE_BYTES
    {
        return Err(SaveError::TooLarge);
    }

    // Canonicalize both the cache root and the source, rejecting symlink escapes:
    // a link inside `documents/` that points elsewhere resolves outside and fails.
    let files_root = files_root
        .canonicalize()
        .map_err(|_| SaveError::NotDownloaded)?;
    let source = source
        .canonicalize()
        .map_err(|_| SaveError::NotDownloaded)?;
    if !ALLOWED_SOURCE_SUBDIRS
        .iter()
        .any(|sub| source.starts_with(files_root.join(sub)))
    {
        return Err(SaveError::NotWritable);
    }
    let metadata = source.metadata().map_err(|_| SaveError::NotDownloaded)?;
    if !metadata.is_file() {
        return Err(SaveError::NotWritable);
    }
    if metadata.len() > MAX_SAVE_BYTES {
        return Err(SaveError::TooLarge);
    }
    if let Some(size) = expected_size
        && metadata.len() != size
    {
        return Err(SaveError::NotDownloaded);
    }

    // The destination directory must exist and must not be the TDLib root
    // (database or files dir) at any depth.
    let parent = dest_dir
        .canonicalize()
        .map_err(|_| SaveError::WriteFailed)?;
    if parent.starts_with(&files_root)
        || files_root
            .parent()
            .is_some_and(|session| parent.starts_with(session.join("tdlib")))
    {
        return Err(SaveError::NotWritable);
    }

    // Abort before staging if a cancel arrived while validating.
    if cancel.load(Ordering::Acquire) {
        return Err(SaveError::Cancelled);
    }
    // Stage once into the destination directory so the publish is same-filesystem.
    let mut staged = tempfile::Builder::new()
        .prefix(".fuzzygram-download-")
        .tempfile_in(&parent)
        .map_err(|_| SaveError::WriteFailed)?;

    {
        let mut source_file = File::open(&source).map_err(|_| SaveError::NotDownloaded)?;
        let limit = expected_size
            .map(|size| size.saturating_add(1))
            .unwrap_or(u64::MAX);
        let mut reader = Read::by_ref(&mut source_file).take(limit);
        let mut buffer = vec![0; 64 * 1024];
        let mut copied = 0u64;
        loop {
            // Poll cancellation each chunk so an abort mid-copy drops the temp file.
            if cancel.load(Ordering::Acquire) {
                return Err(SaveError::Cancelled);
            }
            let count = match reader.read(&mut buffer) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                result => result.map_err(|_| SaveError::NotDownloaded)?,
            };
            if count == 0 {
                break;
            }
            staged
                .write_all(&buffer[..count])
                .map_err(|_| SaveError::WriteFailed)?;
            copied += count as u64;
        }
        if let Some(size) = expected_size
            && copied != size
        {
            return Err(SaveError::NotDownloaded);
        }
        staged
            .as_file()
            .sync_all()
            .map_err(|_| SaveError::WriteFailed)?;
    }

    // Publish without clobbering: retry the same staged temp file with an escalating
    // `name (1).ext`, `name (2).ext` ... up to (999), then give up. A cancel arriving
    // here aborts before the rename, so the temp (and no final file) is left behind.
    let mut n = 0u32;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(SaveError::Cancelled);
        }
        let filename = collision_name(name, n);
        let dest = parent.join(&filename);
        match staged.persist_noclobber(&dest) {
            Ok(_file) => return Ok(dest),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                if n >= MAX_COLLISION_INDEX {
                    return Err(SaveError::TooManyCollisions);
                }
                staged = err.file;
                n += 1;
            }
            Err(_) => return Err(SaveError::WriteFailed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;
    /// A never-set cancellation flag for tests that do not exercise cancellation.
    static NO_CANCEL: AtomicBool = AtomicBool::new(false);

    #[test]
    fn collision_name_handles_all_shapes() {
        assert_eq!(collision_name("report.pdf", 0), "report.pdf");
        assert_eq!(collision_name("report.pdf", 1), "report (1).pdf");
        assert_eq!(collision_name("report", 2), "report (2)");
        assert_eq!(collision_name(".bashrc", 1), ".bashrc (1)");
        assert_eq!(collision_name("archive.tar.gz", 3), "archive.tar (3).gz");
    }

    #[test]
    fn saves_from_every_allowed_source_subdir() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let out = scratch.path().join("out");
        fs::create_dir_all(&out).unwrap();
        for sub in ALLOWED_SOURCE_SUBDIRS {
            let source = root.join(sub).join("cached");
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(&source, b"data").unwrap();
            let path = save_to_dir(
                root.clone(),
                source,
                out.clone(),
                format!("{sub}.bin"),
                Some(4),
                &NO_CANCEL,
            )
            .unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"data", "subdir {sub}");
        }
    }

    #[test]
    fn rejects_sources_outside_allowed_subdirs() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let out = scratch.path().join("out");
        fs::create_dir_all(&out).unwrap();
        for sub in [
            "secret",
            "temp",
            "thumbnails",
            "profile_photos",
            "wallpapers",
        ] {
            let source = root.join(sub).join("cached");
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(&source, b"data").unwrap();
            let err = save_to_dir(
                root.clone(),
                source,
                out.clone(),
                "x.bin".into(),
                Some(4),
                &NO_CANCEL,
            )
            .unwrap_err();
            assert_eq!(err, SaveError::NotWritable, "subdir {sub}");
        }
        // A file directly under the files root is also rejected.
        let root_file = root.join("cached");
        fs::write(&root_file, b"data").unwrap();
        let err = save_to_dir(
            root.clone(),
            root_file,
            out.clone(),
            "x.bin".into(),
            Some(4),
            &NO_CANCEL,
        )
        .unwrap_err();
        assert_eq!(err, SaveError::NotWritable);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_from_allowed_subdir() {
        use std::os::unix::fs::symlink;

        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        let external = scratch.path().join("external");
        fs::write(&external, b"outside").unwrap();
        let source = docs.join("link");
        symlink(&external, &source).unwrap();
        let out = scratch.path().join("out");
        fs::create_dir_all(&out).unwrap();
        let err = save_to_dir(root, source, out, "x.bin".into(), Some(7), &NO_CANCEL).unwrap_err();
        assert_eq!(err, SaveError::NotWritable);
    }

    #[test]
    fn rejects_non_regular_file_and_size_mismatch() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        let out = scratch.path().join("out");
        fs::create_dir_all(&out).unwrap();

        // A directory is not a regular file.
        let dir_source = docs.join("subdir");
        fs::create_dir_all(&dir_source).unwrap();
        let err = save_to_dir(
            root.clone(),
            dir_source,
            out.clone(),
            "x.bin".into(),
            None,
            &NO_CANCEL,
        )
        .unwrap_err();
        assert_eq!(err, SaveError::NotWritable);

        // Length mismatch.
        let source = docs.join("cached");
        fs::write(&source, b"abcd").unwrap();
        let err = save_to_dir(
            root.clone(),
            source.clone(),
            out.clone(),
            "x.bin".into(),
            Some(5),
            &NO_CANCEL,
        )
        .unwrap_err();
        assert_eq!(err, SaveError::NotDownloaded);
    }

    #[test]
    fn rejects_destination_inside_tdlib_root() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        let source = docs.join("cached");
        fs::write(&source, b"data").unwrap();

        // Any depth under the files root.
        let in_files = root.join("subdir");
        fs::create_dir_all(&in_files).unwrap();
        let err = save_to_dir(
            root.clone(),
            source.clone(),
            in_files,
            "x.bin".into(),
            Some(4),
            &NO_CANCEL,
        )
        .unwrap_err();
        assert_eq!(err, SaveError::NotWritable);

        // Under the sibling tdlib database dir.
        let tdlib = scratch.path().join("tdlib");
        let in_db = tdlib.join("subdir");
        fs::create_dir_all(&in_db).unwrap();
        let err = save_to_dir(
            root.clone(),
            source,
            in_db,
            "x.bin".into(),
            Some(4),
            &NO_CANCEL,
        )
        .unwrap_err();
        assert_eq!(err, SaveError::NotWritable);
    }

    #[test]
    fn renames_on_collision_without_overwriting() {
        let scratch = tempfile::tempdir().unwrap();
        let scratch_root = fs::canonicalize(scratch.path()).unwrap();
        let root = scratch_root.join("files");
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        let source = docs.join("cached");
        fs::write(&source, b"original").unwrap();
        let out = scratch_root.join("out");
        fs::create_dir_all(&out).unwrap();

        let p1 = save_to_dir(
            root.clone(),
            source.clone(),
            out.clone(),
            "x.txt".into(),
            Some(8),
            &NO_CANCEL,
        )
        .unwrap();
        assert_eq!(p1, out.join("x.txt"));
        assert_eq!(fs::read(&p1).unwrap(), b"original");

        let p2 = save_to_dir(
            root.clone(),
            source.clone(),
            out.clone(),
            "x.txt".into(),
            Some(8),
            &NO_CANCEL,
        )
        .unwrap();
        assert_eq!(p2, out.join("x (1).txt"));
        assert_eq!(fs::read(&p2).unwrap(), b"original");

        let p3 = save_to_dir(
            root.clone(),
            source,
            out.clone(),
            "x.txt".into(),
            Some(8),
            &NO_CANCEL,
        )
        .unwrap();
        assert_eq!(p3, out.join("x (2).txt"));
        assert_eq!(fs::read(&p3).unwrap(), b"original");

        // The original is never overwritten.
        assert_eq!(fs::read(&p1).unwrap(), b"original");
    }

    #[test]
    fn exact_path_mode_auto_renames_existing_target() {
        let scratch = tempfile::tempdir().unwrap();
        let scratch_root = fs::canonicalize(scratch.path()).unwrap();
        let root = scratch_root.join("files");
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        let source = docs.join("cached");
        fs::write(&source, b"original").unwrap();
        let out = scratch_root.join("out");
        fs::create_dir_all(&out).unwrap();
        let dest = out.join("x.txt");
        fs::write(&dest, b"old").unwrap();

        let path = save_to_path(root, source, dest.clone(), Some(8), &NO_CANCEL).unwrap();
        assert_eq!(path, out.join("x (1).txt"));
        // The user-approved file is untouched.
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert_eq!(fs::read(&path).unwrap(), b"original");
    }

    #[test]
    fn collision_limit_exhaustion_errors() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        let source = docs.join("cached");
        fs::write(&source, b"data").unwrap();
        let out = scratch.path().join("out");
        fs::create_dir_all(&out).unwrap();

        // Pre-create every candidate `x.txt` ... `x (999).txt` (indices 0..=MAX_COLLISION_INDEX),
        // so the copy exhausts the whole collision budget and must give up.
        for n in 0..=MAX_COLLISION_INDEX {
            let name = collision_name("x.txt", n);
            fs::write(out.join(name), b"taken").unwrap();
        }
        let err = save_to_dir(
            root,
            source,
            out.clone(),
            "x.txt".into(),
            Some(4),
            &NO_CANCEL,
        )
        .unwrap_err();
        assert_eq!(err, SaveError::TooManyCollisions);
    }

    #[test]
    fn save_error_display_never_leaks_a_name_or_path() {
        let samples = [
            SaveError::NotDownloaded,
            SaveError::NotWritable,
            SaveError::TooLarge,
            SaveError::WriteFailed,
            SaveError::TooManyCollisions,
            SaveError::Cancelled,
        ];
        for err in samples {
            let text = err.to_string();
            assert!(!text.contains("x.txt"), "{err:?} leaked a name");
            assert!(!text.contains('/'), "{err:?} leaked a path");
        }
        assert_eq!(
            SaveError::NotDownloaded.to_string(),
            "The file is not downloaded yet"
        );
        assert_eq!(
            SaveError::NotWritable.to_string(),
            "This file can't be saved"
        );
        assert_eq!(SaveError::TooLarge.to_string(), "Too large");
        assert_eq!(
            SaveError::WriteFailed.to_string(),
            "Couldn't write to that folder"
        );
        assert_eq!(
            SaveError::TooManyCollisions.to_string(),
            "Too many files with that name"
        );
        assert_eq!(SaveError::Cancelled.to_string(), "Cancelled");
    }

    #[test]
    fn cancelling_before_copy_leaves_dest_empty_and_returns_cancelled() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        let source = docs.join("cached");
        fs::write(&source, b"data").unwrap();
        let out = scratch.path().join("out");
        fs::create_dir_all(&out).unwrap();

        let cancel = AtomicBool::new(true);
        let err =
            save_to_dir(root, source, out.clone(), "x.txt".into(), Some(4), &cancel).unwrap_err();
        assert_eq!(err, SaveError::Cancelled);
        // The destination dir stays empty: nothing was staged, no partial file remains.
        let leftovers: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(leftovers.is_empty(), "left {leftovers:?}");
    }

    #[test]
    fn cancelling_after_staging_leaves_no_file_or_temp() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        let source = docs.join("cached");
        // A large source makes the copy span many chunks, widening the post-staging window
        // so the cancel can (deterministically) land after the temp file exists. The size
        // must be large enough that the copy cannot complete before the polling test thread
        // is scheduled: a fast 2 MiB copy can commit (rename the temp -> final) in under a
        // millisecond, which a loaded runner's descheduled test thread can miss entirely.
        // 256 MiB keeps the staging window open for hundreds of milliseconds.
        let data = vec![7u8; 256 * 1024 * 1024];
        fs::write(&source, &data).unwrap();
        let out = scratch.path().join("out");
        fs::create_dir_all(&out).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (root2, source2, out2) = (root.clone(), source.clone(), out.clone());
        let handle = std::thread::spawn(move || {
            save_to_dir(
                root2,
                source2,
                out2.clone(),
                "x.bin".into(),
                Some(data.len() as u64),
                &worker_cancel,
            )
        });

        // Wait until the staged temp file is visible, then cancel before the commit.
        // Deadline-based poll: on a heavily loaded runner the worker may need more than a
        // fixed number of sleeps to reach the staging window, so wait up to 30 s rather
        // than exposing a fixed iteration budget as a test failure.
        let mut saw_temp = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            let has_temp = fs::read_dir(&out).unwrap().any(|e| {
                let name = e.unwrap().file_name();
                name.to_string_lossy().starts_with(".fuzzygram-download-")
            });
            if has_temp {
                cancel.store(true, Ordering::Release);
                saw_temp = true;
                break;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        assert!(saw_temp, "the staged temp file was never observed");

        let err = handle.join().unwrap().unwrap_err();
        assert_eq!(err, SaveError::Cancelled);
        // No final file and no leftover temp remain in the destination dir.
        let leftovers: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(leftovers.is_empty(), "left {leftovers:?}");
    }
}
