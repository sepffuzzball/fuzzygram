//! Commit a completed document download to a user-chosen path.
//!
//! The caller validates the fetch against the current message and runs this
//! blocking operation off the UI thread. No downloaded file is ever opened
//! as an executable or sent to another application here.

use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use super::document::MAX_DOWNLOAD_BYTES;

pub fn copy_completed(
    files_root: &Path,
    cache_file: &Path,
    expected_len: u64,
    destination: &Path,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    if !destination.is_absolute()
        || !cache_file.is_absolute()
        || !(1..=MAX_DOWNLOAD_BYTES as u64).contains(&expected_len)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    check_cancelled(cancelled)?;
    let files_root = files_root.canonicalize()?;
    let cache_file = cache_file.canonicalize()?;
    if !cache_file.starts_with(files_root.join("documents")) || !cache_file.metadata()?.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let source = File::open(cache_file)?;
    if source.metadata()?.len() != expected_len {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let parent = destination
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .canonicalize()?;
    if parent.starts_with(&files_root)
        || files_root
            .parent()
            .is_some_and(|session| parent.starts_with(session.join("tdlib")))
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let destination = parent.join(destination.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let mut staged = tempfile::Builder::new()
        .prefix(".fuzzygram-download-")
        .tempfile_in(parent)?;
    let mut source = source.take(expected_len + 1);
    let mut buffer = vec![0; 64 * 1024];
    let mut copied = 0;
    loop {
        check_cancelled(cancelled)?;
        let count = match source.read(&mut buffer) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            break;
        }
        staged.write_all(&buffer[..count])?;
        copied += count as u64;
    }
    if copied != expected_len {
        return Err(io::ErrorKind::InvalidData.into());
    }
    staged.as_file().sync_all()?;
    check_cancelled(cancelled)?;
    staged.persist_noclobber(destination).map_err(|e| e.error)?;
    Ok(())
}

fn check_cancelled(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn saves_exact_bytes_without_overwriting() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let source = root.join("documents/cached");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"example").unwrap();
        let dest = scratch.path().join("example.txt");
        let cancelled = AtomicBool::new(false);
        copy_completed(&root, &source, 7, &dest, &cancelled).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"example");
        fs::write(&source, b"changed").unwrap();
        let err = copy_completed(&root, &source, 7, &dest, &cancelled).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dest).unwrap(), b"example");
    }

    #[test]
    fn rejects_incomplete_cancelled_and_non_document_sources() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let source = root.join("documents/cached");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"abc").unwrap();
        let outside = root.join("wrong-cache");
        fs::write(&outside, b"abc").unwrap();
        let dest = scratch.path().join("output");
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            copy_completed(&root, &outside, 3, &dest, &cancelled)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            copy_completed(&root, &source, 4, &dest, &cancelled)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        cancelled.store(true, Ordering::Release);
        assert_eq!(
            copy_completed(&root, &source, 3, &dest, &cancelled)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!dest.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_out_of_cache_and_never_follows_destination_symlinks() {
        use std::os::unix::fs::symlink;

        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("files");
        let docs = root.join("documents");
        fs::create_dir_all(&docs).unwrap();
        let external = scratch.path().join("external");
        fs::write(&external, b"outside").unwrap();
        let false_source = docs.join("link");
        symlink(&external, &false_source).unwrap();
        let output = scratch.path().join("output");
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            copy_completed(&root, &false_source, 7, &output, &cancelled)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!output.exists());

        let source = docs.join("valid");
        fs::write(&source, b"allowed").unwrap();
        symlink(&external, &output).unwrap();
        assert_eq!(
            copy_completed(&root, &source, 7, &output, &cancelled)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&external).unwrap(), b"outside");
    }
}
